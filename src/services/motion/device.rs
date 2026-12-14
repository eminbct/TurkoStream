//! Probe physical adapters off the UI thread via DXGI.
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub name: String,
    pub hybrid: bool,
    pub vendor: u32,
    pub id: String,
    pub issue: Option<String>,
}

const VENDOR_NVIDIA: u32 = 0x10de;
const VENDOR_AMD: u32 = 0x1002;
const VENDOR_INTEL: u32 = 0x8086;

// A single discrete vendor alongside Intel can be pinned by its unique DXGI
// description via mpv's d3d11-adapter.
fn select(vendors: &[u32]) -> Option<usize> {
    if vendors.len() == 1 { return Some(0); }
    let mut discrete = vendors.iter().enumerate().filter(|(_, v)| **v != VENDOR_INTEL);
    let (i, &vendor) = discrete.next()?;
    (matches!(vendor, VENDOR_NVIDIA | VENDOR_AMD) && discrete.next().is_none()).then_some(i)
}

#[cfg(not(windows))]
pub fn detect() -> Device {
    Device::default()
}

#[cfg(windows)]
pub fn detect() -> Device {
    use windows::Win32::Graphics::Dxgi::*;
    use windows::core::Interface;
    let mut adapters = Vec::new();
    // SAFETY: COM objects are scoped to this probe and all outputs are
    // initialized by the typed Windows bindings. Do not use a partial list.
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else { return Device::default() };
        for index in 0.. {
            let adapter = match factory.EnumAdapters1(index) {
                Ok(a) => a,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(_) => return Device::default(),
            };
            let Ok(desc) = adapter.GetDesc1() else { return Device::default() };
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                continue;
            }
            let driver = adapter.CheckInterfaceSupport(&IDXGIDevice::IID).unwrap_or_default();
            adapters.push((desc, driver));
        }
    }
    let vendors: Vec<_> = adapters.iter().map(|(d, _)| d.VendorId).collect();
    let Some(index) = select(&vendors) else {
        return Device {
            issue: Some("Video adaptörü kesin olarak belirlenemedi".into()),
            ..Device::default()
        };
    };
    let (desc, driver) = adapters.swap_remove(index);
    let luid = (desc.AdapterLuid.HighPart as u64) << 32 | u64::from(desc.AdapterLuid.LowPart);
    let hybrid = !adapters.is_empty();
    if hybrid && (desc.Description[0] == 0 || adapters.iter().any(|(a, _)| a.Description == desc.Description)) {
        return Device { issue: Some("Ekran kartları ayırt edilemedi".into()), ..Device::default() };
    }
    let mut device = Device {
        hybrid,
        name: String::from_utf16_lossy(desc.Description.split(|c| *c == 0).next().unwrap_or_default()),
        vendor: desc.VendorId,
        id: format!("{luid:016x}-{:04x}-{driver:016x}", desc.DeviceId),
        issue: None,
    };
    if luid == 0 || desc.DeviceId == 0 {
        device.issue = Some("Ekran kartının kimliği doğrulanamadı".into());
    }
    device
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(windows)]
    #[ignore = "requires a system with a discrete AMD GPU"]
    fn dxgi_live_amd() {
        let caps = super::super::probe();
        assert_eq!(caps.vendor, 0x1002);
        assert!(!caps.device_id.is_empty());
    }

    #[test]
    fn hybrid_requires_one_pinnable_gpu() {
        assert_eq!(select(&[]), None);
        assert_eq!(select(&[VENDOR_INTEL]), Some(0));
        assert_eq!(select(&[VENDOR_INTEL, VENDOR_AMD]), Some(1));
        assert_eq!(select(&[VENDOR_AMD, VENDOR_AMD]), None);
        assert_eq!(select(&[VENDOR_AMD]), Some(0));
        assert_eq!(select(&[VENDOR_INTEL, VENDOR_NVIDIA]), Some(1));
        assert_eq!(select(&[VENDOR_NVIDIA, VENDOR_INTEL]), Some(0));
        assert_eq!(select(&[VENDOR_NVIDIA, VENDOR_NVIDIA]), None);
        assert_eq!(select(&[VENDOR_AMD, VENDOR_NVIDIA]), None);
        assert_eq!(select(&[VENDOR_AMD, VENDOR_INTEL]), Some(0));
    }
}
