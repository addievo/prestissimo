//! The default speaker endpoint's peak level: evidence that sound actually leaves the PC,
//! not just that a playback clock is ticking.

use anyhow::Result;
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};

pub struct Meter(IAudioMeterInformation);

impl Meter {
    pub fn open() -> Result<Meter> {
        prestissimo_media::win::ensure_com();
        // SAFETY: COM activation of the device enumerator and the endpoint's meter.
        unsafe {
            let e: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let dev = e.GetDefaultAudioEndpoint(eRender, eConsole)?;
            Ok(Meter(dev.Activate(CLSCTX_ALL, None)?))
        }
    }

    /// Peak sample level (0..1) on the endpoint since the last call.
    pub fn peak(&self) -> f32 {
        // SAFETY: a plain getter on a live meter.
        unsafe { self.0.GetPeakValue() }.unwrap_or(0.0)
    }
}

/// Active render endpoints: (friendly name, driver description, is default).
pub fn render_devices() -> Result<Vec<(String, String, bool)>> {
    use windows::Win32::Devices::FunctionDiscovery::{PKEY_Device_DeviceDesc, PKEY_Device_FriendlyName};
    use windows::Win32::Media::Audio::DEVICE_STATE_ACTIVE;
    use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
    use windows::Win32::System::Com::STGM_READ;
    prestissimo_media::win::ensure_com();
    // SAFETY: COM enumeration of audio endpoints; strings are copied out before the call returns.
    unsafe {
        let e: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let default_id = e.GetDefaultAudioEndpoint(eRender, eConsole)?.GetId()?.to_string()?;
        let all = e.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        let mut out = Vec::new();
        for i in 0..all.GetCount()? {
            let d = all.Item(i)?;
            let id = d.GetId()?.to_string()?;
            let props = d.OpenPropertyStore(STGM_READ)?;
            let get = |k| props.GetValue(k).ok().and_then(|v| PropVariantToStringAlloc(&v).ok()).and_then(|p| p.to_string().ok()).unwrap_or_default();
            out.push((get(&PKEY_Device_FriendlyName), get(&PKEY_Device_DeviceDesc), id == default_id));
        }
        Ok(out)
    }
}

/// Whether Windows has a default speaker or headphone output right now.
pub fn output_available() -> bool {
    Meter::open().is_ok()
}
