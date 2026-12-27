// File        : idmrs/src/com.rs
// Author      : Hadi Cahyadi <cumulus13@gmail.com>
// Description : Late-bound COM automation against IDM's CIDMLinkTransmitter
//               calling SendLinkToIDM2 (port of IDMan.download in idm.py).

use crate::SendLinkRequest;
use anyhow::{anyhow, Result};
use windows::core::{w, BSTR, GUID, PCWSTR, VARIANT};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM};
use windows::Win32::Globalization::LOCALE_USER_DEFAULT;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, IDispatch, CLSCTX_SERVER, COINIT_APARTMENTTHREADED,
    DISPATCH_METHOD, DISPPARAMS, EXCEPINFO,
};
use windows::Win32::System::Registry::{RegCloseKey, RegOpenKeyExW, HKEY, HKEY_CLASSES_ROOT, KEY_READ};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, EnumWindows, GetWindowTextLengthW, GetWindowTextW, IsWindowVisible, SetForegroundWindow,
    ShowWindow, SW_SHOW,
};

const CLSID_IDMAN: GUID =
    GUID::from_values(0xECF21EAB, 0x3AA8, 0x4355, [0x82, 0xBE, 0xF7, 0x77, 0x99, 0x00, 0x01, 0xDD]);

/// True when IDM's type library is in the default folders (the check idm.py does)
/// or its COM class is registered (IDM installed somewhere else).
pub fn idm_installed() -> bool {
    let tlb = [
        r"c:\Program Files\Internet Download Manager\idmantypeinfo.tlb",
        r"c:\Program Files (x86)\Internet Download Manager\idmantypeinfo.tlb",
    ];
    if tlb.iter().any(|p| std::path::Path::new(p).is_file()) {
        return true;
    }
    // SAFETY: the key handle is only used to close it again.
    unsafe {
        let mut key = HKEY::default();
        let found = RegOpenKeyExW(
            HKEY_CLASSES_ROOT,
            w!("CLSID\\{ECF21EAB-3AA8-4355-82BE-F777990001DD}"),
            0,
            KEY_READ,
            &mut key,
        )
        .is_ok();
        if found {
            let _ = RegCloseKey(key);
        }
        found
    }
}

/// Balances CoInitializeEx on every return path.
struct ComApartment(bool);

impl ComApartment {
    fn enter() -> Self {
        // SAFETY: paired with CoUninitialize in Drop only when it succeeded.
        Self(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok())
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() }
        }
    }
}

fn opt(v: &Option<String>) -> VARIANT {
    match v {
        Some(s) => VARIANT::from(BSTR::from(s.as_str())),
        None => VARIANT::default(), // VT_EMPTY
    }
}

pub fn send_link_to_idm(req: &SendLinkRequest) -> Result<()> {
    // Declared first so it is dropped last, after the IDispatch pointer.
    let _apartment = ComApartment::enter();
    // SAFETY: standard IDispatch late binding; all pointers outlive the calls.
    unsafe {
        let disp: IDispatch = CoCreateInstance(&CLSID_IDMAN, None, CLSCTX_SERVER)
            .map_err(|e| anyhow!("cannot create IDM COM object (is IDM installed?): {e}"))?;

        let names: [PCWSTR; 1] = [w!("SendLinkToIDM2")];
        let mut dispid = 0i32;
        disp.GetIDsOfNames(&GUID::zeroed(), names.as_ptr(), 1, LOCALE_USER_DEFAULT, &mut dispid)
            .map_err(|e| anyhow!("IDM has no SendLinkToIDM2 method: {e}"))?;

        // IDispatch::Invoke takes positional arguments in reverse order.
        let mut args: [VARIANT; 11] = [
            VARIANT::default(),   // reserved2
            opt(&req.user_agent), // reserved1
            VARIANT::from(req.mode.lflag()),
            opt(&req.output),
            opt(&req.path_to_save),
            opt(&req.password),
            opt(&req.user),
            opt(&req.post_data),
            opt(&req.cookie),
            opt(&req.referrer),
            VARIANT::from(BSTR::from(req.link.as_str())),
        ];
        let params = DISPPARAMS {
            rgvarg: args.as_mut_ptr(),
            rgdispidNamedArgs: std::ptr::null_mut(),
            cArgs: args.len() as u32,
            cNamedArgs: 0,
        };
        let mut excep = EXCEPINFO::default();
        let mut arg_err = 0u32;
        disp.Invoke(
            dispid,
            &GUID::zeroed(),
            LOCALE_USER_DEFAULT,
            DISPATCH_METHOD,
            &params,
            None,
            Some(&mut excep),
            Some(&mut arg_err),
        )
        .map_err(|e| {
            let detail = excep.bstrDescription.to_string();
            anyhow!("SendLinkToIDM2 failed: {e} {detail}")
        })?;
    }
    Ok(())
}

unsafe extern "system" fn find_idm(hwnd: HWND, lparam: LPARAM) -> BOOL {
    if IsWindowVisible(hwnd).as_bool() {
        let len = GetWindowTextLengthW(hwnd);
        if len > 0 {
            let mut buf = vec![0u16; len as usize + 1];
            let read = GetWindowTextW(hwnd, &mut buf);
            let title = String::from_utf16_lossy(&buf[..read.max(0) as usize]).to_lowercase();
            if title.contains("internet download manager") {
                // SAFETY: lparam is the &mut Option<HWND> passed by bring_to_top().
                *(lparam.0 as *mut Option<HWND>) = Some(hwnd);
                return BOOL(0);
            }
        }
    }
    BOOL(1)
}

pub fn bring_to_top() {
    let mut found: Option<HWND> = None;
    // SAFETY: EnumWindows calls the callback synchronously while `found` is alive.
    unsafe {
        let _ = EnumWindows(Some(find_idm), LPARAM(&mut found as *mut _ as isize));
        if let Some(hwnd) = found {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
            let _ = BringWindowToTop(hwnd);
        }
    }
}
