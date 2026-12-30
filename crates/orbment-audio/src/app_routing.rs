use std::ffi::c_void;

use anyhow::{Context, Result, anyhow, bail};
use windows::{
    Win32::{
        Foundation::ERROR_NOT_FOUND,
        Media::Audio::{EDataFlow, ERole, eCapture, eCommunications, eConsole, eMultimedia},
        System::{SystemInformation::OSVERSIONINFOW, WinRT::RoGetActivationFactory},
    },
    core::{HRESULT, HSTRING, IInspectable_Vtbl, Interface},
};

windows_core::imp::define_interface!(
    IAudioPolicyConfigFactory,
    AudioPolicyConfigVtable,
    0xab3d4648_e242_459f_b02f_541c70306324
);
windows_core::imp::interface_hierarchy!(
    IAudioPolicyConfigFactory,
    windows_core::IUnknown,
    windows_core::IInspectable
);
windows_core::imp::define_interface!(
    IAudioPolicyConfigFactoryDownlevel,
    AudioPolicyConfigVtable,
    0x2a59116d_6c4f_45e0_a74f_707e3fef9258
);
windows_core::imp::interface_hierarchy!(
    IAudioPolicyConfigFactoryDownlevel,
    windows_core::IUnknown,
    windows_core::IInspectable
);

#[repr(C)]
pub struct AudioPolicyConfigVtable {
    base: IInspectable_Vtbl,
    // Both Windows interfaces have nineteen methods before the persisted route setter.
    preceding_methods: [usize; 19],
    set_endpoint:
        unsafe extern "system" fn(*mut c_void, u32, EDataFlow, ERole, *mut c_void) -> HRESULT,
    get_endpoint:
        unsafe extern "system" fn(*mut c_void, u32, EDataFlow, ERole, *mut *mut c_void) -> HRESULT,
    clear_endpoints: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PersistedRoute {
    Follow,
    Fixed(String),
    Mixed,
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn RtlGetVersion(version: *mut OSVERSIONINFOW) -> i32;
}

pub(crate) enum AppRouting {
    Modern(IAudioPolicyConfigFactory),
    Downlevel(IAudioPolicyConfigFactoryDownlevel),
}

impl AppRouting {
    pub(crate) fn new() -> Result<Self> {
        let mut version = OSVERSIONINFOW {
            dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
            ..Default::default()
        };
        let status = unsafe { RtlGetVersion(&mut version) };
        if status < 0 {
            anyhow::bail!("RtlGetVersion: NTSTATUS {status:#x}");
        }
        let class = HSTRING::from("Windows.Media.Internal.AudioPolicyConfig");
        // The Windows AudioPolicyConfig Version21H2 boundary is build 21390, not build 19044.
        if version.dwBuildNumber >= 21390 {
            Ok(Self::Modern(
                unsafe { RoGetActivationFactory(&class) }
                    .context("RoGetActivationFactory(IAudioPolicyConfigFactory, 21390+)")?,
            ))
        } else {
            Ok(Self::Downlevel(
                unsafe { RoGetActivationFactory(&class) }
                    .context("RoGetActivationFactory(IAudioPolicyConfigFactory, downlevel)")?,
            ))
        }
    }

    pub(crate) fn route(
        &self,
        pid: u32,
        flow: EDataFlow,
        device_id: &str,
        communications: bool,
    ) -> Result<()> {
        let device = HSTRING::from(endpoint_interface_id(device_id, flow));
        self.set_raw(pid, flow, &device, communications)
    }

    pub(crate) fn clear(&self, pid: u32, flow: EDataFlow, communications: bool) -> Result<()> {
        let empty = HSTRING::new();
        self.set_raw(pid, flow, &empty, communications)
    }

    pub(crate) fn persisted(&self, pid: u32, flow: EDataFlow) -> Result<PersistedRoute> {
        let console = self.persisted_role(pid, flow, eConsole)?;
        let multimedia = self.persisted_role(pid, flow, eMultimedia)?;
        Ok(combine_persisted(console, multimedia))
    }

    pub(crate) fn verify(
        &self,
        pid: u32,
        flow: EDataFlow,
        expected: Option<&str>,
        communications: bool,
    ) -> Result<()> {
        for role in roles(communications) {
            let actual = self.persisted_role(pid, flow, *role)?;
            if !matches_expected(actual.as_deref(), expected) {
                bail!(
                    "Persisted endpoint verification mismatch (pid={pid}, role={}): expected {expected:?}, got {actual:?}",
                    role.0
                );
            }
        }
        Ok(())
    }

    fn raw_and_vtable(&self) -> (*mut c_void, &AudioPolicyConfigVtable) {
        match self {
            Self::Modern(interface) => (interface.as_raw(), interface.vtable()),
            Self::Downlevel(interface) => (interface.as_raw(), interface.vtable()),
        }
    }

    fn set_raw(
        &self,
        pid: u32,
        flow: EDataFlow,
        device: &HSTRING,
        communications: bool,
    ) -> Result<()> {
        const { assert!(size_of::<HSTRING>() == size_of::<*mut c_void>()) };
        let (raw, vtable) = self.raw_and_vtable();
        for role in roles(communications) {
            unsafe {
                (vtable.set_endpoint)(raw, pid, flow, *role, std::mem::transmute_copy(device)).ok()
            }
            .with_context(|| {
                format!(
                    "SetPersistedDefaultAudioEndpoint(pid={pid}, role={})",
                    role.0
                )
            })?;
        }
        Ok(())
    }

    fn persisted_role(&self, pid: u32, flow: EDataFlow, role: ERole) -> Result<Option<String>> {
        const { assert!(size_of::<HSTRING>() == size_of::<*mut c_void>()) };
        let (raw, vtable) = self.raw_and_vtable();
        let mut device = HSTRING::new();
        let hr = unsafe {
            (vtable.get_endpoint)(
                raw,
                pid,
                flow,
                role,
                std::ptr::from_mut(&mut device).cast::<*mut c_void>(),
            )
        };
        if hr == HRESULT::from_win32(ERROR_NOT_FOUND.0) {
            return Ok(None);
        }
        hr.ok().with_context(|| {
            format!(
                "GetPersistedDefaultAudioEndpoint(pid={pid}, role={})",
                role.0
            )
        })?;
        if device.is_empty() {
            return Ok(None);
        }
        let text = device.to_string_lossy();
        parse_endpoint_id(&text)
            .map(Some)
            .ok_or_else(|| anyhow!("Unrecognized persisted audio endpoint: {text}"))
    }
}

fn roles(communications: bool) -> &'static [ERole] {
    const ALL: [ERole; 3] = [eConsole, eMultimedia, eCommunications];
    &ALL[..if communications { 3 } else { 2 }]
}

fn parse_endpoint_id(raw: &str) -> Option<String> {
    const PREFIX: &str = r"\\?\SWD#MMDEVAPI#";
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed
        .get(..PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(PREFIX))
    {
        let id = trimmed[PREFIX.len()..].split('#').next()?.trim();
        return (!id.is_empty()).then(|| id.to_owned());
    }
    (trimmed.starts_with('{') && !trimmed.contains('#')).then(|| trimmed.to_owned())
}

fn combine_persisted(console: Option<String>, multimedia: Option<String>) -> PersistedRoute {
    match (console, multimedia) {
        (None, None) => PersistedRoute::Follow,
        (Some(left), Some(right)) if left.eq_ignore_ascii_case(&right) => {
            PersistedRoute::Fixed(left)
        }
        _ => PersistedRoute::Mixed,
    }
}

fn matches_expected(actual: Option<&str>, expected: Option<&str>) -> bool {
    match (actual, expected) {
        (None, None) => true,
        (Some(left), Some(right)) => left.eq_ignore_ascii_case(right),
        _ => false,
    }
}

fn endpoint_interface_id(id: &str, flow: EDataFlow) -> String {
    let suffix = if flow == eCapture {
        "#{2eef81be-33fa-4800-9670-1cd474972c3f}"
    } else {
        "#{e6327cad-dcec-4949-ae8a-991e976a79d2}"
    };
    format!(r"\\?\SWD#MMDEVAPI#{id}{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Media::Audio::eRender;

    #[test]
    fn persisted_routes_use_device_interface_paths_for_each_flow() {
        assert_eq!(
            endpoint_interface_id("endpoint", eRender),
            r"\\?\SWD#MMDEVAPI#endpoint#{e6327cad-dcec-4949-ae8a-991e976a79d2}"
        );
        assert_eq!(
            endpoint_interface_id("endpoint", eCapture),
            r"\\?\SWD#MMDEVAPI#endpoint#{2eef81be-33fa-4800-9670-1cd474972c3f}"
        );
    }

    #[test]
    fn parse_endpoint_id_handles_interface_paths_bare_ids_and_invalid_values() {
        let id = "{0.0.0.00000000}.{12345678-1234-1234-1234-123456789abc}";
        assert_eq!(
            parse_endpoint_id(&endpoint_interface_id(id, eRender)).as_deref(),
            Some(id)
        );
        assert_eq!(
            parse_endpoint_id(&format!(r"\\?\swd#mmdevapi#{id}#{{2eef81be}}")).as_deref(),
            Some(id)
        );
        assert_eq!(parse_endpoint_id(id).as_deref(), Some(id));
        assert_eq!(parse_endpoint_id(""), None);
        assert_eq!(parse_endpoint_id("中文设备"), None);
        assert_eq!(parse_endpoint_id(r"\\?\SWD#MMDEVAPI##{guid}"), None);
    }

    #[test]
    fn combine_persisted_and_verify_match_case_insensitively() {
        assert_eq!(combine_persisted(None, None), PersistedRoute::Follow);
        assert_eq!(
            combine_persisted(Some("{ABC}".into()), Some("{abc}".into())),
            PersistedRoute::Fixed("{ABC}".into())
        );
        assert_eq!(
            combine_persisted(Some("{a}".into()), None),
            PersistedRoute::Mixed
        );
        assert_eq!(
            combine_persisted(Some("{a}".into()), Some("{b}".into())),
            PersistedRoute::Mixed
        );
        assert!(matches_expected(None, None));
        assert!(matches_expected(Some("{ABC}"), Some("{abc}")));
        assert!(!matches_expected(Some("{a}"), None));
        assert!(!matches_expected(None, Some("{a}")));
    }
}
