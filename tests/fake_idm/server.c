/* Out-of-process fake of IDMan.exe. `fake_idm.exe /register <tlb>` registers it.
 * Every SendLinkToIDM2 call is appended to calls.txt next to the exe.
 * A link containing "fail" returns E_FAIL. */
#define COBJMACROS
#include <windows.h>
#include <oleauto.h>
#include <stdio.h>
#include <wchar.h>

static const GUID LIBID = {0xECF21EAB, 0x3AA8, 0x4355, {0x82, 0xBE, 0xF7, 0x77, 0x99, 0x00, 0x01, 0xDD}};
static const GUID IID_V1 = {0x11111111, 0x2222, 0x3333, {0x44, 0x44, 0x55, 0x55, 0x55, 0x55, 0x55, 0x01}};
static const GUID IID_V2 = {0x11111111, 0x2222, 0x3333, {0x44, 0x44, 0x55, 0x55, 0x55, 0x55, 0x55, 0x02}};
#define CLSID_TEXT L"{11111111-2222-3333-4444-555555555503}"
static const GUID CLSID_FAKE = {0x11111111, 0x2222, 0x3333, {0x44, 0x44, 0x55, 0x55, 0x55, 0x55, 0x55, 0x03}};

static void write_value(FILE *f, const VARIANT *v) {
    char buf[4096];
    if (v->vt == VT_BSTR) {
        WideCharToMultiByte(CP_UTF8, 0, v->bstrVal ? v->bstrVal : L"", -1, buf, sizeof buf, NULL, NULL);
        fprintf(f, "%s|", buf);
    } else if (v->vt == VT_EMPTY) fprintf(f, "<empty>|");
    else fprintf(f, "<vt%d>|", v->vt);
}

static HRESULT record(BSTR *s, long flags, VARIANT r1, VARIANT r2) {
    wchar_t path[MAX_PATH];
    GetModuleFileNameW(NULL, path, MAX_PATH);
    wcscpy(wcsrchr(path, L'\\') + 1, L"calls.txt");
    FILE *f = _wfopen(path, L"ab");
    if (!f) return E_FAIL;
    for (int i = 0; i < 8; i++) {
        char buf[4096];
        WideCharToMultiByte(CP_UTF8, 0, s[i] ? s[i] : L"", -1, buf, sizeof buf, NULL, NULL);
        fprintf(f, "%s|", buf);
    }
    fprintf(f, "%ld|", flags);
    write_value(f, &r1);
    write_value(f, &r2);
    fprintf(f, "\n");
    fclose(f);
    return s[0] && wcsstr(s[0], L"fail") ? E_FAIL : S_OK;
}

#ifdef DUAL
#define BASE_METHODS 7
#else
#define BASE_METHODS 3
#endif

static ITypeInfo *iface_info;
static void *vtbl[BASE_METHODS + 2];
static struct { void **v; } object = {vtbl};

static HRESULT WINAPI qi(void *t, REFIID iid, void **out) {
    if (IsEqualIID(iid, &IID_IUnknown) || IsEqualIID(iid, &IID_V1) || IsEqualIID(iid, &IID_V2)
#ifdef DUAL
        || IsEqualIID(iid, &IID_IDispatch)
#endif
    ) { *out = t; return S_OK; }
    *out = NULL;
    return E_NOINTERFACE;
}
static ULONG WINAPI addref(void *t) { (void)t; return 2; }
static ULONG WINAPI release(void *t) { (void)t; return 1; }
static HRESULT WINAPI send1(void *t, BSTR url) { (void)t; (void)url; return E_NOTIMPL; }
static HRESULT WINAPI send2(void *t, BSTR a, BSTR b, BSTR c, BSTR d, BSTR e, BSTR f, BSTR g, BSTR h, long flags,
                            VARIANT r1, VARIANT r2) {
    (void)t;
    BSTR s[8] = {a, b, c, d, e, f, g, h};
    return record(s, flags, r1, r2);
}
#ifdef DUAL
static HRESULT WINAPI d_count(void *t, UINT *n) { (void)t; *n = 1; return S_OK; }
static HRESULT WINAPI d_info(void *t, UINT i, LCID l, ITypeInfo **o) {
    (void)t; (void)i; (void)l; ITypeInfo_AddRef(iface_info); *o = iface_info; return S_OK;
}
static HRESULT WINAPI d_ids(void *t, REFIID r, LPOLESTR *n, UINT c, LCID l, DISPID *o) {
    (void)t; (void)r; (void)l; return DispGetIDsOfNames(iface_info, n, c, o);
}
static HRESULT WINAPI d_invoke(void *t, DISPID id, REFIID r, LCID l, WORD fl, DISPPARAMS *p, VARIANT *res,
                               EXCEPINFO *ex, UINT *err) {
    (void)r; (void)l; return DispInvoke(t, iface_info, id, fl, p, res, ex, err);
}
#endif

static HRESULT WINAPI cf_qi(IClassFactory *t, REFIID iid, void **out) {
    if (IsEqualIID(iid, &IID_IUnknown) || IsEqualIID(iid, &IID_IClassFactory)) { *out = t; return S_OK; }
    *out = NULL;
    return E_NOINTERFACE;
}
static ULONG WINAPI cf_ref(IClassFactory *t) { (void)t; return 2; }
static HRESULT WINAPI cf_create(IClassFactory *t, IUnknown *outer, REFIID iid, void **out) {
    (void)t; (void)outer; return qi(&object, iid, out);
}
static HRESULT WINAPI cf_lock(IClassFactory *t, BOOL b) { (void)t; (void)b; return S_OK; }
static IClassFactoryVtbl cf_vtbl = {cf_qi, cf_ref, cf_ref, cf_create, cf_lock};
static IClassFactory factory = {&cf_vtbl};

static int set(const wchar_t *key, const wchar_t *value) {
    return RegSetKeyValueW(HKEY_CLASSES_ROOT, key, NULL, REG_SZ, value, (DWORD)(wcslen(value) + 1) * 2) == ERROR_SUCCESS;
}

int wmain(int argc, wchar_t **argv) {
    CoInitializeEx(NULL, COINIT_APARTMENTTHREADED);
    if (argc > 2 && !wcscmp(argv[1], L"/register")) {
        wchar_t exe[MAX_PATH];
        GetModuleFileNameW(NULL, exe, MAX_PATH);
        ITypeLib *lib;
        if (FAILED(LoadTypeLibEx(argv[2], REGKIND_NONE, &lib)) || FAILED(RegisterTypeLib(lib, argv[2], NULL))) return 2;
        return set(L"CLSID\\" CLSID_TEXT L"\\LocalServer32", exe) ? 0 : 3;
    }
    ITypeLib *lib;
    if (FAILED(LoadRegTypeLib(&LIBID, 1, 0, 0, &lib)) || FAILED(ITypeLib_GetTypeInfoOfGuid(lib, &IID_V2, &iface_info)))
        return 4;
    int i = 0;
    vtbl[i++] = (void *)qi;
    vtbl[i++] = (void *)addref;
    vtbl[i++] = (void *)release;
#ifdef DUAL
    vtbl[i++] = (void *)d_count;
    vtbl[i++] = (void *)d_info;
    vtbl[i++] = (void *)d_ids;
    vtbl[i++] = (void *)d_invoke;
#endif
    vtbl[i++] = (void *)send1;
    vtbl[i++] = (void *)send2;
    DWORD cookie;
    if (FAILED(CoRegisterClassObject(&CLSID_FAKE, (IUnknown *)&factory, CLSCTX_LOCAL_SERVER, REGCLS_MULTIPLEUSE, &cookie)))
        return 5;
    SetTimer(NULL, 0, 60000, NULL); /* exit by itself */
    MSG msg;
    while (GetMessageW(&msg, NULL, 0, 0) > 0) {
        if (msg.message == WM_TIMER && msg.hwnd == NULL) break;
        DispatchMessageW(&msg);
    }
    return 0;
}
