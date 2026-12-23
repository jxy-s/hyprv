//! Typed access to WMI: scopes, objects, methods and event queries.
//!
//! Every call blocks on an RPC round trip. Never call from the UI thread.

use std::ffi::c_void;
use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use windows::Win32::Foundation::{E_FAIL, RPC_E_TOO_LATE, SysAllocStringLen};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, CoIncrementMTAUsage, CoInitializeSecurity,
    CoSetProxyBlanket, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL, RPC_C_AUTHN_LEVEL_DEFAULT,
    RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows::Win32::System::Ole::{
    SafeArrayCreateVector, SafeArrayGetElement, SafeArrayGetLBound, SafeArrayGetUBound,
    SafeArrayGetVartype, SafeArrayPutElement,
};
use windows::Win32::System::Rpc::{RPC_C_AUTHN_WINNT, RPC_C_AUTHZ_NONE};
use windows::Win32::System::Variant::{
    VARENUM, VARIANT, VARIANT_0_0, VT_ARRAY, VT_BOOL, VT_BSTR, VT_EMPTY, VT_I1, VT_I2, VT_I4,
    VT_I8, VT_INT, VT_NULL, VT_R4, VT_R8, VT_UI1, VT_UI2, VT_UI4, VT_UI8, VT_UINT, VT_UNKNOWN,
};
use windows::Win32::System::Wmi::{
    IEnumWbemClassObject, IWbemClassObject, IWbemLocator, IWbemObjectTextSrc, IWbemServices,
    WBEM_E_CALL_CANCELLED, WBEM_E_NOT_FOUND, WBEM_E_PROVIDER_LOAD_FAILURE, WBEM_E_QUOTA_VIOLATION,
    WBEM_E_TYPE_MISMATCH, WBEM_FLAG_FORWARD_ONLY, WBEM_FLAG_RETURN_IMMEDIATELY,
    WBEM_FLAG_RETURN_WBEM_COMPLETE, WBEM_INFINITE, WbemLocator, WbemObjectTextSrc,
};
use windows::core::{BSTR, HRESULT, HSTRING, IUnknown, Interface, PCWSTR};

/// A failed WMI call. Reach it with `error.downcast_ref::<WmiError>()`.
#[derive(Clone, Debug)]
pub struct WmiError {
    pub hr: HRESULT,
    pub context: String,
}

impl fmt::Display for WmiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (0x{:08X}", self.context, self.hr.0)?;
        let message = self.hr.message();
        if !message.is_empty() {
            write!(f, ": {}", message.trim_end())?;
        }
        f.write_str(")")
    }
}

impl std::error::Error for WmiError {}

fn error(hr: HRESULT, context: String) -> anyhow::Error {
    WmiError { hr, context }.into()
}

fn check<T>(result: windows::core::Result<T>, context: impl FnOnce() -> String) -> Result<T> {
    result.map_err(|e| error(e.code(), context()))
}

/// Whether `error` means the provider dropped out briefly, as it does under
/// load. The same request usually succeeds moments later.
pub fn is_transient(error: &anyhow::Error) -> bool {
    error.downcast_ref::<WmiError>().is_some_and(|e| {
        [
            WBEM_E_CALL_CANCELLED,
            WBEM_E_PROVIDER_LOAD_FAILURE,
            WBEM_E_QUOTA_VIOLATION,
        ]
        .iter()
        .any(|code| code.0 == e.hr.0)
    })
}

/// Runs a read again, for about three seconds, while it fails transiently.
fn retry_read<T>(read: impl FnMut() -> Result<T>) -> Result<T> {
    retry_with(std::thread::sleep, read)
}

fn retry_with<T>(
    mut pause: impl FnMut(Duration),
    mut read: impl FnMut() -> Result<T>,
) -> Result<T> {
    for delay in [100, 200, 400, 800, 1500] {
        match read() {
            Err(e) if is_transient(&e) => pause(Duration::from_millis(delay)),
            result => return result,
        }
    }
    read()
}

/// Puts every thread that never initializes COM into the multithreaded
/// apartment. Call once, before any other use of this module.
pub fn init() -> Result<()> {
    unsafe {
        check(CoIncrementMTAUsage(), || "Couldn't start COM".into())?;
        match CoInitializeSecurity(
            None,
            -1,
            None,
            None,
            RPC_C_AUTHN_LEVEL_DEFAULT,
            RPC_C_IMP_LEVEL_IMPERSONATE,
            None,
            EOAC_NONE,
            None,
        ) {
            Err(e) if e.code() != RPC_E_TOO_LATE => {
                Err(error(e.code(), "Couldn't set COM security".into()))
            }
            _ => Ok(()),
        }
    }
}

/// Quotes and escapes `s` as a WQL string literal.
pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if matches!(c, '\\' | '\'') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('\'');
    out
}

/// A connection to one WMI namespace.
#[derive(Clone)]
pub struct Scope {
    services: IWbemServices,
}

// Created and used only in the multithreaded apartment, where proxies are free-threaded.
unsafe impl Send for Scope {}
unsafe impl Sync for Scope {}

impl Scope {
    /// Connects to a local namespace such as `root\virtualization\v2`.
    pub fn connect(namespace: &str) -> Result<Scope> {
        let empty = BSTR::new();
        unsafe {
            let locator: IWbemLocator = check(
                CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER),
                || "Couldn't create the WMI locator".into(),
            )?;
            let services = check(
                locator.ConnectServer(
                    &BSTR::from(format!(r"\\.\{namespace}")),
                    &empty,
                    &empty,
                    &empty,
                    0,
                    &empty,
                    None,
                ),
                || format!("Couldn't connect to {namespace}"),
            )?;
            check(
                CoSetProxyBlanket(
                    &services,
                    RPC_C_AUTHN_WINNT,
                    RPC_C_AUTHZ_NONE,
                    PCWSTR::null(),
                    RPC_C_AUTHN_LEVEL_CALL,
                    RPC_C_IMP_LEVEL_IMPERSONATE,
                    None,
                    EOAC_NONE,
                ),
                || format!("Couldn't set security on {namespace}"),
            )?;
            Ok(Scope { services })
        }
    }

    pub fn query(&self, wql: &str) -> Result<Vec<Object>> {
        let mut rows = Vec::new();
        self.query_into(wql, &mut rows)?;
        Ok(rows)
    }

    /// Like [`query`](Self::query), but rows read before a failure stay in `rows`.
    pub(crate) fn query_into(&self, wql: &str, rows: &mut Vec<Object>) -> Result<()> {
        let start = rows.len();
        retry_read(|| {
            rows.truncate(start);
            self.query_once(wql, rows)
        })
    }

    /// [`query_into`](Self::query_into) without retries.
    pub(crate) fn query_once(&self, wql: &str, rows: &mut Vec<Object>) -> Result<()> {
        let context = || format!("Query failed: {wql}");
        let rowset = check(
            unsafe {
                self.services.ExecQuery(
                    &BSTR::from("WQL"),
                    &BSTR::from(wql),
                    WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                    None,
                )
            },
            context,
        )?;
        loop {
            let mut batch: [Option<IWbemClassObject>; 16] = Default::default();
            let mut count = 0;
            let hr = unsafe { rowset.Next(WBEM_INFINITE, &mut batch, &mut count) };
            rows.extend(batch.into_iter().flatten().map(|raw| self.wrap(raw)));
            check(hr.ok(), context)?;
            if (count as usize) < 16 {
                return Ok(());
            }
        }
    }

    pub fn query_one(&self, wql: &str) -> Result<Option<Object>> {
        Ok(self.query(wql)?.into_iter().next())
    }

    /// Fetches an instance or a class by path.
    pub fn get(&self, path: &str) -> Result<Object> {
        retry_read(|| self.get_once(path))
    }

    fn get_once(&self, path: &str) -> Result<Object> {
        let mut raw = None;
        check(
            unsafe {
                self.services.GetObject(
                    &BSTR::from(path),
                    WBEM_FLAG_RETURN_WBEM_COMPLETE,
                    None,
                    Some(&mut raw),
                    None,
                )
            },
            || format!("Couldn't get {path}"),
        )?;
        raw.map(|raw| self.wrap(raw))
            .ok_or_else(|| error(E_FAIL, format!("WMI returned nothing for {path}")))
    }

    /// The only instance of a singleton class.
    pub fn instance_of(&self, class: &str) -> Result<Object> {
        self.query_one(&format!("SELECT * FROM {class}"))?
            .ok_or_else(|| {
                error(
                    HRESULT(WBEM_E_NOT_FOUND.0),
                    format!("{class} has no instance"),
                )
            })
    }

    pub fn subscribe(&self, wql: &str) -> Result<Subscription> {
        let events = check(
            unsafe {
                self.services.ExecNotificationQuery(
                    &BSTR::from("WQL"),
                    &BSTR::from(wql),
                    WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                    None,
                )
            },
            || format!("Couldn't subscribe: {wql}"),
        )?;
        Ok(Subscription {
            events,
            scope: self.clone(),
        })
    }

    fn wrap(&self, raw: IWbemClassObject) -> Object {
        Object {
            raw,
            scope: self.clone(),
        }
    }
}

/// A running event query. Dropping it cancels the query.
pub struct Subscription {
    events: IEnumWbemClassObject,
    scope: Scope,
}

unsafe impl Send for Subscription {}

impl Subscription {
    /// Waits for the next event. `None` means the timeout passed.
    pub fn next(&self, timeout: Duration) -> Result<Option<Object>> {
        let timeout = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
        let mut event = [None];
        let mut count = 0;
        let hr = unsafe { self.events.Next(timeout, &mut event, &mut count) };
        check(hr.ok(), || "The WMI subscription failed".into())?;
        let [event] = event;
        Ok(event.map(|raw| self.scope.wrap(raw)))
    }
}

/// A WMI instance, class, or method parameter set.
///
/// `Clone` shares the underlying object; [`duplicate`](Self::duplicate) copies it.
#[derive(Clone)]
pub struct Object {
    raw: IWbemClassObject,
    scope: Scope,
}

unsafe impl Send for Object {}
unsafe impl Sync for Object {}

impl Object {
    /// `__PATH`. Only `SELECT *` rows and fetched objects have one.
    pub fn path(&self) -> Result<String> {
        self.system_property("__PATH")
    }

    pub fn class_name(&self) -> Result<String> {
        self.system_property("__CLASS")
    }

    fn system_property(&self, name: &str) -> Result<String> {
        self.get(name)?.ok_or_else(|| {
            error(
                HRESULT(WBEM_E_NOT_FOUND.0),
                format!("The WMI object has no {name}"),
            )
        })
    }

    /// `None` when the property is NULL or missing; an error when it cannot
    /// be represented as `T`.
    pub fn get<T: FromVariant>(&self, name: &str) -> Result<Option<T>> {
        let mut value = VARIANT::default();
        let got = unsafe {
            self.raw
                .Get(&HSTRING::from(name), 0, &mut value, None, None)
        };
        match got {
            Err(e) if e.code().0 == WBEM_E_NOT_FOUND.0 => return Ok(None),
            other => check(other, || format!("Couldn't read {name}"))?,
        }
        if matches!(value.vt(), VT_NULL | VT_EMPTY) {
            return Ok(None);
        }
        match T::from_variant(&value, &self.scope) {
            Some(value) => Ok(Some(value)),
            None => Err(error(
                HRESULT(WBEM_E_TYPE_MISMATCH.0),
                format!("{name} has an unexpected value (type {})", value.vt().0),
            )),
        }
    }

    /// A CIM `Reference` takes the target's path string, not an `&Object`.
    pub fn set<T: ToVariant>(&self, name: &str, value: T) -> Result<()> {
        let value = check(value.to_variant(), || format!("Couldn't convert {name}"))?;
        self.put(name, &value)
    }

    /// Sets a property to NULL.
    pub fn clear(&self, name: &str) -> Result<()> {
        let mut null = VARIANT::default();
        unsafe { (*null.Anonymous.Anonymous).vt = VT_NULL };
        self.put(name, &null)
    }

    fn put(&self, name: &str, value: &VARIANT) -> Result<()> {
        check(
            unsafe { self.raw.Put(&HSTRING::from(name), 0, value, 0) },
            || format!("Couldn't set {name}"),
        )
    }

    /// WMI DTD 2.0 XML, the only embedded-instance text Hyper-V accepts.
    pub fn cim_xml(&self) -> Result<String> {
        const WMI_DTD_2_0: u32 = 2;
        let context = || "Couldn't serialize the WMI object".to_string();
        unsafe {
            let source: IWbemObjectTextSrc = check(
                CoCreateInstance(&WbemObjectTextSrc, None, CLSCTX_INPROC_SERVER),
                context,
            )?;
            let text = check(source.GetText(0, &self.raw, WMI_DTD_2_0, None), context)?;
            Ok(String::from_utf16_lossy(&text))
        }
    }

    /// A blank instance of this class.
    pub fn spawn_instance(&self) -> Result<Object> {
        check(unsafe { self.raw.SpawnInstance(0) }, || {
            "Couldn't create a WMI instance".into()
        })
        .map(|raw| self.scope.wrap(raw))
    }

    pub fn duplicate(&self) -> Result<Object> {
        check(unsafe { self.raw.Clone() }, || {
            "Couldn't copy the WMI object".into()
        })
        .map(|raw| self.scope.wrap(raw))
    }

    /// Objects associated with this one, optionally through association class
    /// `assoc` and of class `result`.
    pub fn associated(&self, assoc: Option<&str>, result: Option<&str>) -> Result<Vec<Object>> {
        let mut wql = format!("ASSOCIATORS OF {{{}}}", self.path()?);
        if assoc.is_some() || result.is_some() {
            wql.push_str(" WHERE");
        }
        for (key, class) in [("AssocClass", assoc), ("ResultClass", result)] {
            if let Some(class) = class {
                wql.push_str(&format!(" {key}={class}"));
            }
        }
        self.scope.query(&wql)
    }

    /// An empty in-parameter set for `method`.
    pub fn params(&self, method: &str) -> Result<Object> {
        let class = self.scope.get(&self.class_name()?)?;
        let context = || format!("Couldn't prepare {method}");
        let (mut input, mut output) = (None, None);
        check(
            unsafe {
                class
                    .raw
                    .GetMethod(&HSTRING::from(method), 0, &mut input, &mut output)
            },
            context,
        )?;
        let input: IWbemClassObject =
            input.ok_or_else(|| error(E_FAIL, format!("{method} takes no parameters")))?;
        check(unsafe { input.SpawnInstance(0) }, context).map(|raw| self.scope.wrap(raw))
    }

    /// Invokes a method that changes nothing, such as `GetKeyProtector`. Unlike
    /// [`call`](Self::call), it tries again when the provider drops out.
    pub fn call_read_only(&self, method: &str, params: Option<&Object>) -> Result<Object> {
        retry_read(|| self.call(method, params))
    }

    /// Invokes `method` and returns its raw out-parameters. The caller checks
    /// `ReturnValue`. Never retried: a failed call may still have taken effect.
    pub fn call(&self, method: &str, params: Option<&Object>) -> Result<Object> {
        let path = BSTR::from(self.path()?);
        let mut output = None;
        check(
            unsafe {
                self.scope.services.ExecMethod(
                    &path,
                    &BSTR::from(method),
                    WBEM_FLAG_RETURN_WBEM_COMPLETE,
                    None,
                    params.map(|p| &p.raw),
                    Some(&mut output),
                    None,
                )
            },
            || format!("{method} failed"),
        )?;
        output
            .map(|raw| self.scope.wrap(raw))
            .ok_or_else(|| error(E_FAIL, format!("{method} returned nothing")))
    }
}

pub trait FromVariant: Sized {
    /// `None` when `value` does not hold a `Self`. Never called for NULL.
    fn from_variant(value: &VARIANT, scope: &Scope) -> Option<Self>;
}

fn inner(value: &VARIANT) -> &VARIANT_0_0 {
    unsafe { &value.Anonymous.Anonymous }
}

impl FromVariant for String {
    fn from_variant(value: &VARIANT, _: &Scope) -> Option<Self> {
        (value.vt() == VT_BSTR)
            .then(|| String::from_utf16_lossy(unsafe { &inner(value).Anonymous.bstrVal }))
    }
}

impl FromVariant for bool {
    fn from_variant(value: &VARIANT, _: &Scope) -> Option<Self> {
        (value.vt() == VT_BOOL).then(|| unsafe { inner(value).Anonymous.boolVal.as_bool() })
    }
}

fn integer(value: &VARIANT) -> Option<i128> {
    let data = &inner(value).Anonymous;
    Some(unsafe {
        match value.vt() {
            VT_I1 => (data.bVal as i8).into(),
            VT_UI1 => data.bVal.into(),
            VT_I2 => data.iVal.into(),
            VT_UI2 => data.uiVal.into(),
            VT_I4 | VT_INT => data.lVal.into(),
            VT_UI4 | VT_UINT => data.ulVal.into(),
            VT_I8 => data.llVal.into(),
            VT_UI8 => data.ullVal.into(),
            // 64-bit CIM integers travel as decimal strings.
            VT_BSTR => String::from_utf16_lossy(&data.bstrVal)
                .trim()
                .parse()
                .ok()?,
            _ => return None,
        }
    })
}

macro_rules! integer_from_variant {
    ($($type:ty),*) => {$(
        impl FromVariant for $type {
            fn from_variant(value: &VARIANT, _: &Scope) -> Option<Self> {
                integer(value)?.try_into().ok()
            }
        }
    )*};
}
integer_from_variant!(u8, u16, u64, i32, i64);

impl FromVariant for u32 {
    fn from_variant(value: &VARIANT, _: &Scope) -> Option<Self> {
        let n = integer(value)?;
        // CIM uint32 travels as VT_I4, so the top half of the range arrives negative.
        n.try_into()
            .ok()
            .or_else(|| i32::try_from(n).ok().map(|n| n as u32))
    }
}

impl FromVariant for f64 {
    fn from_variant(value: &VARIANT, _: &Scope) -> Option<Self> {
        let data = &inner(value).Anonymous;
        match value.vt() {
            VT_R4 => Some(unsafe { data.fltVal }.into()),
            VT_R8 => Some(unsafe { data.dblVal }),
            _ => integer(value).map(|n| n as f64),
        }
    }
}

impl FromVariant for SystemTime {
    fn from_variant(value: &VARIANT, scope: &Scope) -> Option<Self> {
        parse_datetime(&String::from_variant(value, scope)?)
    }
}

impl FromVariant for Object {
    fn from_variant(value: &VARIANT, scope: &Scope) -> Option<Self> {
        if value.vt() != VT_UNKNOWN {
            return None;
        }
        let unknown: &Option<IUnknown> = unsafe { &inner(value).Anonymous.punkVal };
        Some(scope.wrap(unknown.as_ref()?.cast().ok()?))
    }
}

impl<T: FromVariant> FromVariant for Vec<T> {
    fn from_variant(value: &VARIANT, scope: &Scope) -> Option<Self> {
        if value.vt().0 & VT_ARRAY.0 == 0 {
            return None;
        }
        unsafe {
            let array = inner(value).Anonymous.parray;
            if array.is_null() {
                return None;
            }
            // Hyper-V returns some arrays declared as objects with string
            // elements, so trust only the actual element type.
            let vt = SafeArrayGetVartype(array).ok()?;
            if !matches!(
                vt,
                VT_BSTR
                    | VT_UNKNOWN
                    | VT_BOOL
                    | VT_I1
                    | VT_UI1
                    | VT_I2
                    | VT_UI2
                    | VT_I4
                    | VT_UI4
                    | VT_I8
                    | VT_UI8
                    | VT_R4
                    | VT_R8
            ) {
                return None;
            }
            let (first, last) = (
                SafeArrayGetLBound(array, 1).ok()?,
                SafeArrayGetUBound(array, 1).ok()?,
            );
            let mut out = Vec::with_capacity((last - first + 1).max(0) as usize);
            for index in first..=last {
                let mut element = VARIANT::default();
                let slot: &mut VARIANT_0_0 = &mut element.Anonymous.Anonymous;
                SafeArrayGetElement(array, &index, (&raw mut slot.Anonymous).cast()).ok()?;
                slot.vt = vt;
                out.push(T::from_variant(&element, scope)?);
            }
            Some(out)
        }
    }
}

/// `yyyymmddHHMMSS.mmmmmmsUUU`, where `sUUU` is the offset from UTC in minutes.
fn parse_datetime(s: &str) -> Option<SystemTime> {
    if s.len() != 25 || !s.is_ascii() || s.as_bytes()[14] != b'.' {
        return None;
    }
    let field = |from: usize, to: usize| -> Option<i64> { s[from..to].parse().ok() };
    let (year, month, day) = (field(0, 4)?, field(4, 6)?, field(6, 8)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let offset = match s.as_bytes()[21] {
        b'+' => field(22, 25)?,
        b'-' => -field(22, 25)?,
        _ => return None,
    };
    // Days since 1970-01-01, counting years from March so leap days come last.
    let year = if month <= 2 { year - 1 } else { year };
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let days = 365 * year + year / 4 - year / 100 + year / 400 + day_of_year - 719_468;
    let seconds =
        days * 86_400 + field(8, 10)? * 3600 + (field(10, 12)? - offset) * 60 + field(12, 14)?;
    let micros = field(15, 21)?;
    UNIX_EPOCH.checked_add(Duration::from_micros(
        u64::try_from(seconds * 1_000_000 + micros).ok()?,
    ))
}

pub trait ToVariant {
    fn to_variant(self) -> windows::core::Result<VARIANT>;
}

// `BSTR::from("")` is a null pointer, which WMI reads as NULL rather than as
// an empty string.
fn bstr(s: &str) -> BSTR {
    let wide: Vec<u16> = s.encode_utf16().collect();
    unsafe { SysAllocStringLen(Some(&wide)) }
}

impl ToVariant for &str {
    fn to_variant(self) -> windows::core::Result<VARIANT> {
        Ok(bstr(self).into())
    }
}

impl ToVariant for String {
    fn to_variant(self) -> windows::core::Result<VARIANT> {
        self.as_str().to_variant()
    }
}

impl ToVariant for &String {
    fn to_variant(self) -> windows::core::Result<VARIANT> {
        self.as_str().to_variant()
    }
}

impl ToVariant for bool {
    fn to_variant(self) -> windows::core::Result<VARIANT> {
        Ok(self.into())
    }
}

impl ToVariant for u8 {
    fn to_variant(self) -> windows::core::Result<VARIANT> {
        Ok(self.into())
    }
}

impl ToVariant for u16 {
    fn to_variant(self) -> windows::core::Result<VARIANT> {
        Ok(i32::from(self).into())
    }
}

impl ToVariant for u32 {
    fn to_variant(self) -> windows::core::Result<VARIANT> {
        Ok((self as i32).into())
    }
}

impl ToVariant for i32 {
    fn to_variant(self) -> windows::core::Result<VARIANT> {
        Ok(self.into())
    }
}

impl ToVariant for u64 {
    fn to_variant(self) -> windows::core::Result<VARIANT> {
        self.to_string().to_variant()
    }
}

impl ToVariant for i64 {
    fn to_variant(self) -> windows::core::Result<VARIANT> {
        self.to_string().to_variant()
    }
}

impl ToVariant for &Object {
    fn to_variant(self) -> windows::core::Result<VARIANT> {
        Ok(self.raw.cast::<IUnknown>()?.into())
    }
}

/// An element type of an array property.
pub trait ArrayElement {
    #[doc(hidden)]
    const VT: VARENUM;
    /// Calls `put` with the pointer `SafeArrayPutElement` expects.
    #[doc(hidden)]
    fn with_pointer<R>(&self, put: impl FnOnce(*const c_void) -> R) -> R;
}

impl ArrayElement for &str {
    const VT: VARENUM = VT_BSTR;
    fn with_pointer<R>(&self, put: impl FnOnce(*const c_void) -> R) -> R {
        let raw = bstr(self).into_raw();
        let result = put(raw.cast());
        drop(unsafe { BSTR::from_raw(raw) });
        result
    }
}

impl ArrayElement for String {
    const VT: VARENUM = VT_BSTR;
    fn with_pointer<R>(&self, put: impl FnOnce(*const c_void) -> R) -> R {
        self.as_str().with_pointer(put)
    }
}

impl ArrayElement for u8 {
    const VT: VARENUM = VT_UI1;
    fn with_pointer<R>(&self, put: impl FnOnce(*const c_void) -> R) -> R {
        put((&raw const *self).cast())
    }
}

impl ArrayElement for u16 {
    const VT: VARENUM = VT_I4;
    fn with_pointer<R>(&self, put: impl FnOnce(*const c_void) -> R) -> R {
        let wide = i32::from(*self);
        put((&raw const wide).cast())
    }
}

impl ArrayElement for u32 {
    const VT: VARENUM = VT_I4;
    fn with_pointer<R>(&self, put: impl FnOnce(*const c_void) -> R) -> R {
        put((&raw const *self).cast())
    }
}

impl<T: ArrayElement> ToVariant for &[T] {
    fn to_variant(self) -> windows::core::Result<VARIANT> {
        unsafe {
            let array = SafeArrayCreateVector(T::VT, 0, self.len() as u32);
            if array.is_null() {
                return Err(windows::Win32::Foundation::E_OUTOFMEMORY.into());
            }
            // The variant owns the array from here on, including on error.
            let mut value = VARIANT::default();
            let slot: &mut VARIANT_0_0 = &mut value.Anonymous.Anonymous;
            slot.vt = VARENUM(VT_ARRAY.0 | T::VT.0);
            slot.Anonymous.parray = array;
            for (index, element) in self.iter().enumerate() {
                let index = index as i32;
                element.with_pointer(|p| SafeArrayPutElement(array, &index, p))?;
            }
            Ok(value)
        }
    }
}

impl<T: ArrayElement, const N: usize> ToVariant for &[T; N] {
    fn to_variant(self) -> windows::core::Result<VARIANT> {
        self.as_slice().to_variant()
    }
}

impl<T: ArrayElement> ToVariant for &Vec<T> {
    fn to_variant(self) -> windows::core::Result<VARIANT> {
        self.as_slice().to_variant()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn datetime_applies_the_utc_offset() {
        let at = |s| {
            parse_datetime(s).map(|t| t.duration_since(UNIX_EPOCH).unwrap_or_default().as_micros())
        };
        assert_eq!(at("19700101000000.000001+000"), Some(1));
        assert_eq!(at("20240229120000.000000+000"), Some(1_709_208_000_000_000));
        assert_eq!(at("20240229120000.000000-060"), Some(1_709_211_600_000_000));
        assert_eq!(at("16010101000000.000000+000"), None);
        assert_eq!(at("00000000000030.000000:000"), None);
    }

    #[test]
    fn a_missing_namespace_means_hyper_v_is_unavailable() {
        init().expect("COM");
        let error = Scope::connect(r"root\virtualization\hyprv-missing")
            .err()
            .expect("an error");
        assert_eq!(
            crate::vm::ConnectStatus::from(&error),
            crate::vm::ConnectStatus::HyperVUnavailable
        );
    }

    #[test]
    fn reads_are_retried_only_while_the_provider_is_out() {
        // Fails `failures` times with `hr`, then succeeds.
        let run = |hr: i32, failures: usize| {
            let (mut calls, mut waited) = (0, Duration::ZERO);
            let result = retry_with(
                |delay| waited += delay,
                || {
                    calls += 1;
                    if calls > failures {
                        Ok(())
                    } else {
                        Err(error(HRESULT(hr), "read".into()))
                    }
                },
            );
            (result.is_ok(), calls, waited)
        };
        for hr in [0x80041032u32, 0x80041013, 0x8004106C] {
            assert_eq!(run(hr as i32, 2), (true, 3, Duration::from_millis(300)));
        }
        let outage = run(WBEM_E_CALL_CANCELLED.0, usize::MAX);
        assert_eq!(outage, (false, 6, Duration::from_secs(3)));
        assert_eq!(run(WBEM_E_NOT_FOUND.0, 1), (false, 1, Duration::ZERO));
    }

    #[test]
    fn quote_escapes_backslash_and_quote() {
        assert_eq!(quote(r"a\b'c"), r"'a\\b\'c'");
    }

    #[test]
    fn empty_strings_are_not_null() {
        let value = "".to_variant().expect("variant");
        let raw: *const c_void = unsafe { std::mem::transmute_copy(&inner(&value).Anonymous) };
        assert!(!raw.is_null());
    }
}
