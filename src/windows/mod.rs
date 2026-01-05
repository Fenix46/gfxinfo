use serde::Deserialize;
use std::{error::Error, ptr::null_mut};
use windows::{
  Win32::System::Performance::{
    PDH_CSTATUS_BAD_COUNTERNAME, PDH_CSTATUS_VALID_DATA, PDH_FMT_DOUBLE, PdhAddCounterW,
    PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterValue, PdhGetRawCounterValue,
    PdhOpenQueryW,
  },
  Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, DXGI_ADAPTER_DESC1,
  },
  core::PCWSTR,
};
use wmi::{COMLibrary, WMIConnection};

use crate::{Gpu, GpuInfo};

#[cfg(feature = "nvidia")]
use crate::nvidia;

#[derive(Debug)]
pub struct WindowsGpu {
  total_vram: u64,

  vendor: String,
  model: String,
  family: String,
  device_id: u32,
}

impl Gpu for WindowsGpu {
  fn vendor(&self) -> &str {
    &self.vendor
  }

  fn model(&self) -> &str {
    &self.model
  }

  fn family(&self) -> &str {
    &self.family
  }

  fn device_id(&self) -> &u32 {
    &self.device_id
  }

  #[cfg(feature = "gpu_info")]
  fn info(&self) -> Box<dyn GpuInfo> {
    Box::new(WindowsGpuInfo {
      total_vram: self.total_vram,
    })
  }
}

#[cfg(feature = "gpu_info")]
pub struct WindowsGpuInfo {
  // This is grabbed in the WindowsGpu struct
  total_vram: u64,
}

#[cfg(feature = "gpu_info")]
impl GpuInfo for WindowsGpuInfo {
  fn total_vram(&self) -> u64 {
    self.total_vram
  }

  fn used_vram(&self) -> u64 {
    unsafe { counter_value("\\GPU Adapter Memory(*)\\Dedicated Usage".to_string()).unwrap_or(0) }
  }

  fn load_pct(&self) -> u32 {
    unsafe {
      counter_value("\\GPU Engine(*)\\Utilization Percentage".to_string()).unwrap_or(0) as u32
    }
  }

  fn temperature(&self) -> u32 {
    // TODO: fix
    0
  }
}

#[derive(Deserialize)]
#[serde(rename = "Win32_VideoController")]
#[serde(rename_all = "PascalCase")]
struct WMIGpu {
  #[serde(default)]
  name: Option<String>,
  #[serde(default)]
  video_processor: Option<String>,
  #[serde(default)]
  adapter_compatibility: Option<String>,
  #[serde(default)]
  device_id: Option<String>,
  #[serde(default)]
  adapter_ram: Option<u64>,
}

#[derive(Debug)]
struct DxgiAdapterInfo {
  description: String,
  dedicated_video_memory: u64,
}

/// Get VRAM via DXGI by enumerating adapters and selecting the best one
fn get_vram_via_dxgi() -> Result<u64, Box<dyn Error>> {
  unsafe {
    let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
    let mut adapters: Vec<DxgiAdapterInfo> = Vec::new();
    let mut adapter_index = 0;

    loop {
      let adapter: Result<IDXGIAdapter1, _> = factory.EnumAdapters1(adapter_index);
      match adapter {
        Ok(adapter) => {
          let mut desc = DXGI_ADAPTER_DESC1::default();
          adapter.GetDesc1(&mut desc)?;

          // Convert wide string description to Rust String
          let description = String::from_utf16_lossy(&desc.Description)
            .trim_end_matches('\0')
            .to_string();

          // Filter out Microsoft Basic adapters
          if !description.contains("Microsoft Basic Render Driver")
            && !description.contains("Microsoft Basic Display Adapter")
          {
            adapters.push(DxgiAdapterInfo {
              description,
              dedicated_video_memory: desc.DedicatedVideoMemory as u64,
            });
          }

          adapter_index += 1;
        }
        Err(_) => break, // No more adapters
      }
    }

    // Sort by DedicatedVideoMemory (highest first) and pick the best
    adapters.sort_by(|a, b| b.dedicated_video_memory.cmp(&a.dedicated_video_memory));

    if let Some(best_adapter) = adapters.first() {
      Ok(best_adapter.dedicated_video_memory)
    } else {
      Err("No suitable DXGI adapter found".into())
    }
  }
}

pub fn active_gpu() -> Result<Box<dyn Gpu>, Box<dyn Error>> {
  // Prefer using the easy Nvidia library
  #[cfg(feature = "nvidia")]
  {
    let gpu = nvidia::active_gpu();
    if let Ok(gpu) = gpu {
      return Ok(Box::new(gpu));
    }
  }

  let com = COMLibrary::new()?;
  let wmi = WMIConnection::new(com)?;
  let mut gpus: Vec<WMIGpu> = wmi.raw_query("SELECT * FROM Win32_VideoController")?;

  // Filter out "Microsoft Basic" GPUs
  gpus.retain(|g| {
    !g.name
      .as_ref()
      .map(|n| n.contains("Microsoft Basic"))
      .unwrap_or(false)
  });

  // Sort by AdapterRAM (highest first) and pick the best GPU
  gpus.sort_by(|a, b| {
    let a_ram = a.adapter_ram.unwrap_or(0);
    let b_ram = b.adapter_ram.unwrap_or(0);
    b_ram.cmp(&a_ram)
  });

  let gpu = match gpus.first() {
    Some(gpu) => gpu,
    None => return Err("No GPU found".into()),
  };

  // Get VRAM via DXGI (preferred) with WMI fallback
  let total_vram = get_vram_via_dxgi()
    .unwrap_or_else(|_| gpu.adapter_ram.unwrap_or(0));

  Ok(Box::new(WindowsGpu {
    total_vram,

    vendor: gpu
      .video_processor
      .as_ref()
      .map(|s| s.clone())
      .unwrap_or_else(|| "Unknown".to_string()),
    model: gpu
      .name
      .as_ref()
      .map(|s| s.clone())
      .unwrap_or_else(|| "Unknown".to_string()),
    family: gpu
      .adapter_compatibility
      .as_ref()
      .map(|s| s.clone())
      .unwrap_or_else(|| "Unknown".to_string()),
    // TODO: fix
    device_id: 0x0,
  }))
}

pub unsafe fn counter_value(counter_path: String) -> Result<u64, Box<dyn Error>> {
  let query = null_mut();
  let status = unsafe { PdhOpenQueryW(None, 0, query) };

  if status != 0 {
    return Err(format!("Could not open query: {}", status).into());
  }

  let counter_path = PCWSTR(
    counter_path
      .encode_utf16()
      .chain(std::iter::once(0))
      .collect::<Vec<u16>>()
      .as_ptr(),
  );

  let counter = null_mut();

  let status = unsafe { PdhAddCounterW(*query, counter_path, 0, counter) };

  if status != 0 {
    return Err(format!("Could not add counter: {}", status).into());
  }

  let value = null_mut();
  let status = unsafe { PdhCollectQueryData(*query) };

  if status != 0 {
    return Err(format!("Could not collect query data: {}", status).into());
  }

  let status = unsafe { PdhGetFormattedCounterValue(*counter, PDH_FMT_DOUBLE, None, value) };

  if status != 0 {
    return Err(format!("Could not get raw counter value: {}", status).into());
  }

  let mut raw_value = unsafe { (*value).Anonymous.doubleValue.round() as u64 };

  // Close query
  let status = unsafe { PdhCloseQuery(*query) };

  if status != 0 {
    return Err(format!("Could not close query: {}", status).into());
  }

  Ok(raw_value)
}
