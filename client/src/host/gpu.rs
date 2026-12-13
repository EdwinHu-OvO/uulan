//! Adapter choices shared by the settings UI and the FFmpeg encoder.

use anyhow::{bail, Result};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIDevice, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE};

pub struct Adapter {
    pub id: String,
    pub name: String,
    pub index: u32,
    vendor: u32,
    luid: (i32, u32),
}

pub fn adapters() -> Vec<Adapter> {
    let mut choices = Vec::new();
    let mut seen = Vec::new();
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else { return choices };
        for index in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(index) else { break };
            let Ok(desc) = adapter.GetDesc1() else { continue };
            let luid = (desc.AdapterLuid.HighPart, desc.AdapterLuid.LowPart);
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0
                || !matches!(desc.VendorId, 0x1002 | 0x10de)
                || seen.contains(&luid)
            {
                continue;
            }
            seen.push(luid);
            // Persist PCI identity instead of an enumeration index, which can change after a
            // reboot. Identical adapters are distinguished by their occurrence in the list.
            let pci = format!("pci:{:04x}:{:04x}:{:08x}:{:02x}:", desc.VendorId, desc.DeviceId, desc.SubSysId, desc.Revision);
            let ordinal = choices.iter().filter(|a: &&Adapter| a.id.starts_with(&pci)).count();
            let name = String::from_utf16_lossy(&desc.Description).trim_end_matches('\0').to_string();
            choices.push(Adapter { id: format!("{pci}{ordinal}"), name, index, vendor: desc.VendorId, luid });
        }
    }
    choices
}

pub fn requested(selection: &str) -> bool {
    !selection.is_empty() && !selection.eq_ignore_ascii_case("output")
}

/// FFmpeg bridge selectors use -2 for the capture device and -1 for the first vendor match.
pub fn target(selection: &str, capture: &ID3D11Device, capture_vendor: u32) -> Result<(i32, u32)> {
    let adapters = adapters();
    let (index, vendor) = resolve(selection, capture_vendor, &adapters)?;
    let selected = if index == -1 {
        adapters.iter().find(|a| a.vendor == vendor)
    } else {
        adapters.iter().find(|a| a.index as i32 == index)
    };
    if let Some(selected) = selected {
        let dxgi: IDXGIDevice = capture.cast()?;
        let desc = unsafe { dxgi.GetAdapter()?.GetDesc()? };
        if selected.luid == (desc.AdapterLuid.HighPart, desc.AdapterLuid.LowPart) {
            // An explicit choice of the output GPU can use the original textures directly.
            return Ok((-2, capture_vendor));
        }
    }
    Ok((index, vendor))
}

fn resolve(selection: &str, capture_vendor: u32, adapters: &[Adapter]) -> Result<(i32, u32)> {
    let selection = selection.to_ascii_lowercase();
    match selection.as_str() {
        "" | "output" => Ok((-2, capture_vendor)),
        "amd" => Ok((-1, 0x1002)),
        "nvidia" => Ok((-1, 0x10de)),
        value if value.starts_with("pci:") => {
            let Some(adapter) = adapters.iter().find(|a| a.id == value) else {
                bail!("所选编码 GPU 不可用，请在设置中重新选择编码 GPU");
            };
            Ok((adapter.index as i32, adapter.vendor))
        }
        value => {
            let Ok(index) = value.parse::<i32>() else {
                bail!("编码 GPU 必须为 output、amd、nvidia、DXGI 适配器编号或设置中保存的 GPU 标识");
            };
            if index < 0 {
                bail!("DXGI 适配器编号不能为负数");
            }
            Ok((index, 0))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_gpu_resolves_after_adapter_reordering() {
        let id = "pci:1002:13c0:00000000:00:0";
        let mut adapters = vec![Adapter { id: id.into(), name: "AMD".into(), index: 1, vendor: 0x1002, luid: (0, 1) }];
        assert_eq!(resolve(id, 0x10de, &adapters).unwrap(), (1, 0x1002));
        adapters[0].index = 3;
        assert_eq!(resolve(id, 0x10de, &adapters).unwrap(), (3, 0x1002));
        assert!(resolve(id, 0x10de, &[]).is_err());
    }

    #[test]
    fn output_and_legacy_cli_selectors() {
        assert_eq!(resolve("output", 0x10de, &[]).unwrap(), (-2, 0x10de));
        assert_eq!(resolve("AMD", 0x10de, &[]).unwrap(), (-1, 0x1002));
        assert_eq!(resolve("nvidia", 0x1002, &[]).unwrap(), (-1, 0x10de));
        assert_eq!(resolve("1", 0x10de, &[]).unwrap(), (1, 0));
        assert!(!requested("output"));
        assert!(requested("amd"));
        assert!(resolve("-1", 0x10de, &[]).is_err());
        assert!(resolve("unknown", 0x10de, &[]).is_err());
    }
}
