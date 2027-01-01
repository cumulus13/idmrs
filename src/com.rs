// File        : idmrs/src/com.rs
// Author      : Hadi Cahyadi <cumulus13@gmail.com>
// Description : Calls ICIDMLinkTransmitter2::SendLinkToIDM2 the way pyidm does
//               through comtypes: load IDM's type library, look the coclass and
//               interface up BY NAME, and invoke through that interface.
//
// {ECF21EAB-3AA8-4355-82BE-F777990001DD} is the LIBID of the type library, not
// the CLSID of the class. Using it as a CLSID fails with 0x80040154.

use crate::SendLinkRequest;
use anyhow::{anyhow, Context, Result};
use std::ffi::c_void;
use windows::core::{w, IUnknown, Interface, BSTR, GUID, HSTRING, PCWSTR, VARIANT};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, ITypeInfo, ITypeLib, CLSCTX_SERVER, COINIT_APARTMENTTHREADED,
    DISPATCH_METHOD, DISPPARAMS, EXCEPINFO, TKIND_COCLASS, TKIND_DISPATCH, TKIND_INTERFACE, TYPEKIND,
};
use windows::Win32::System::Ole::{LoadRegTypeLib, LoadTypeLibEx, REGKIND_NONE, TYPEFLAG_FDUAL};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, EnumWindows, GetWindowTextLengthW, GetWindowTextW, IsWindowVisible, SetForegroundWindow,
    ShowWindow, SW_SHOW,
};

const LIBID_IDMAN: GUID = GUID::from_u128(0xECF21EAB_3AA8_4355_82BE_F777990001DD);
const TLB_FILES: [&str; 2] = [
    r"c:\Program Files\Internet Download Manager\idmantypeinfo.tlb",
    r"c:\Program Files (x86)\Internet Download Manager\idmantypeinfo.tlb",
];
const COCLASS: &str = "CIDMLinkTransmitter";
const INTERFACE: &str = "ICIDMLinkTransmitter2";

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

/// The registered type library first, then the file in IDM's folder (pyidm's order).
fn type_library() -> Result<(ITypeLib, String)> {
    // SAFETY: plain type library loading; the returned interface is reference counted.
    unsafe {
        let registered = match LoadRegTypeLib(&LIBID_IDMAN, 1, 0, 0) {
            Ok(lib) => return Ok((lib, "registered type library".into())),
            Err(e) => e,
        };
        for file in TLB_FILES.iter().filter(|f| std::path::Path::new(f).is_file()) {
            if let Ok(lib) = LoadTypeLibEx(&HSTRING::from(*file), REGKIND_NONE) {
                return Ok((lib, (*file).to_string()));
            }
        }
        Err(anyhow!("IDM type library not found (is IDM installed?): {registered}"))
    }
}

fn find_type(lib: &ITypeLib, name: &str, kinds: &[TYPEKIND]) -> Result<ITypeInfo> {
    // SAFETY: indexes stay below GetTypeInfoCount.
    unsafe {
        for i in 0..lib.GetTypeInfoCount() {
            let mut found = BSTR::new();
            let mut help = 0u32;
            lib.GetDocumentation(i as i32, Some(&mut found), None, &mut help, None)?;
            if found.to_string().eq_ignore_ascii_case(name) && kinds.contains(&lib.GetTypeInfoType(i)?) {
                return Ok(lib.GetTypeInfo(i)?);
            }
        }
    }
    Err(anyhow!("'{name}' is not in IDM's type library"))
}

fn type_guid(info: &ITypeInfo) -> Result<(GUID, TYPEKIND, u16)> {
    // SAFETY: the TYPEATTR is copied from and released immediately.
    unsafe {
        let attr = info.GetTypeAttr()?;
        let out = ((*attr).guid, (*attr).typekind, (*attr).wTypeFlags);
        info.ReleaseTypeAttr(attr);
        Ok(out)
    }
}

/// Everything needed to call IDM, resolved without starting it.
struct Transmitter {
    source: String,
    clsid: GUID,
    iid: GUID,
    /// Describes the interface's vtable; used for the call itself.
    info: ITypeInfo,
    memid: i32,
}

fn resolve() -> Result<Transmitter> {
    let (lib, source) = type_library()?;
    let (clsid, ..) = type_guid(&find_type(&lib, COCLASS, &[TKIND_COCLASS])?)?;
    let mut info = find_type(&lib, INTERFACE, &[TKIND_INTERFACE, TKIND_DISPATCH])?;
    let (iid, kind, flags) = type_guid(&info)?;
    // SAFETY: for a dual interface, implemented type -1 is its vtable description.
    unsafe {
        if kind == TKIND_DISPATCH && flags & TYPEFLAG_FDUAL.0 as u16 != 0 {
            let href = info.GetRefTypeOfImplType(u32::MAX)?;
            info = info.GetRefTypeInfo(href)?;
        }
    }
    let names: [PCWSTR; 1] = [w!("SendLinkToIDM2")];
    let mut memid = 0i32;
    // SAFETY: one name, one id.
    unsafe { info.GetIDsOfNames(names.as_ptr(), 1, &mut memid) }.context("IDM has no SendLinkToIDM2 method")?;
    Ok(Transmitter { source, clsid, iid, info, memid })
}

/// True when IDM's type library can be loaded. Does not start IDM.
pub fn idm_installed() -> bool {
    let _apartment = ComApartment::enter();
    type_library().is_ok()
}

/// Human readable report for `idmrs --check-com`. Creates the object, sends nothing.
pub fn diagnose() -> Result<String> {
    let _apartment = ComApartment::enter();
    let t = resolve()?;
    let _object = create(&t)?;
    Ok(format!(
        "type library : {}\n{COCLASS} : {:?}\n{INTERFACE} : {:?}\nSendLinkToIDM2 : found, COM object created",
        t.source, t.clsid, t.iid
    ))
}

/// The IDM object, queried for ICIDMLinkTransmitter2.
struct Object(*mut c_void);

impl Drop for Object {
    fn drop(&mut self) {
        // SAFETY: a COM interface pointer owns one reference and starts with IUnknown.
        drop(unsafe { IUnknown::from_raw(self.0) });
    }
}

fn create(t: &Transmitter) -> Result<Object> {
    // SAFETY: QueryInterface stores an owned pointer on success.
    unsafe {
        let unknown: IUnknown = CoCreateInstance(&t.clsid, None, CLSCTX_SERVER)
            .map_err(|e| anyhow!("cannot create IDM's {COCLASS} {:?}: {e}", t.clsid))?;
        let mut raw = std::ptr::null_mut();
        unknown.query(&t.iid, &mut raw).ok().with_context(|| format!("IDM object has no {INTERFACE}"))?;
        Ok(Object(raw))
    }
}

fn opt(v: &Option<String>) -> VARIANT {
    match v {
        Some(s) => VARIANT::from(BSTR::from(s.as_str())),
        None => VARIANT::default(), // VT_EMPTY
    }
}

pub fn send_link_to_idm(req: &SendLinkRequest) -> Result<()> {
    // Declared first so it is dropped last, after every interface pointer.
    let _apartment = ComApartment::enter();
    let t = resolve()?;
    let object = create(&t)?;

    // Positional arguments are passed in reverse order.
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
    let mut params = DISPPARAMS {
        rgvarg: args.as_mut_ptr(),
        rgdispidNamedArgs: std::ptr::null_mut(),
        cArgs: args.len() as u32,
        cNamedArgs: 0,
    };
    let mut result = VARIANT::default();
    let mut excep = EXCEPINFO::default();
    let mut arg_err = u32::MAX;
    // SAFETY: `object` is the interface `t.info` describes; all pointers outlive the call.
    unsafe { t.info.Invoke(object.0, t.memid, DISPATCH_METHOD, &mut params, &mut result, &mut excep, &mut arg_err) }
        .map_err(|e| {
            let detail = excep.bstrDescription.to_string();
            let argument = if arg_err == u32::MAX { String::new() } else { format!(" (argument #{})", 11 - arg_err) };
            anyhow!("SendLinkToIDM2 failed: {e} {detail}{argument}")
        })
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
