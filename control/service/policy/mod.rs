//! The decisions about services that every OS shares, made by C and called
//! here: what a definition may be, what is stored of it, which services fit
//! beside each other, and the state machine. `host/service/policy.h` is the
//! contract; no rule and no sentence of it is repeated in Rust.
//!
//! This file is the only one with `unsafe`. A handle of C is a type here that
//! releases it on drop. What it lends lives as long as the borrow of the
//! handle, and a change needs `&mut`. A handle may move to another thread and
//! is used by one at a time, so it is `Send` and not `Sync`.
//!
//! Nothing here reads a file, a clock or the environment, and nothing panics
//! for an input: a refused one is an [`Error`] with the reason of C, which is
//! printable ASCII. It can quote names (of a service, a setting, a variable or a
//! secret) and an address, but no value of `env`, `image.build.args`, `command`,
//! `args` or a secret.
#![cfg_attr(not(test), allow(dead_code, reason = "the container backend (tasks 15 and 16) uses it"))]

use std::{
    ffi::{CStr, c_char},
    fmt,
    marker::PhantomData,
    ptr::{self, NonNull},
};

// Nothing names the crate, whose library a linker would then leave out. On
// macOS the C core that build.rs links has the same functions.
#[cfg(not(target_os = "macos"))]
use hamn_policy_sys as _;

// The decisions that only the container backend needs. Each file owns one and
// takes plain values, so every system tests those of Windows too.
pub mod accounting;
pub mod addresses;
pub mod change;
pub mod engine;
pub mod folders;
pub mod identity;
pub mod limits;
pub mod resources;
pub mod system;

#[cfg(test)]
mod random;
#[cfg(test)]
mod tests;

/// Whose rules: the names of `image.profile` and the form of a stored path. An
/// argument and no `cfg`, so that each system tests both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum Host {
    Posix = 0,
    Windows = 1,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// The rule that the input breaks, or "" where the function gives none.
    Invalid(String),
    /// Says nothing about the input.
    NoMemory,
    /// The settings do not fit in config.yaml, or are not UTF-8.
    NotStorable(String),
    /// `kind: Profile`, which is no service.
    DockerVm(String),
}

const OK: i32 = 0;
const NO_MEMORY: i32 = 2;
const NOT_STORABLE: i32 = 3;
const DOCKER_VM: i32 = 4;
const REASON_CAP: usize = 2048;
/// The largest definition in bytes, as a file and as config.yaml.
pub const TEXT_CAP: usize = 65536;

/// The buffer of 2 KiB that C writes a reason into.
struct Reason([u8; REASON_CAP]);

impl Reason {
    fn new() -> Self {
        Self([0; REASON_CAP])
    }

    fn as_mut_ptr(&mut self) -> *mut c_char {
        self.0.as_mut_ptr().cast()
    }

    fn result(&self, status: i32) -> Result<(), Error> {
        let text = || {
            let bytes = self.0.split(|byte| *byte == 0).next().unwrap_or_default();
            String::from_utf8_lossy(bytes).into_owned()
        };
        match status {
            OK => Ok(()),
            NO_MEMORY => Err(Error::NoMemory),
            NOT_STORABLE => Err(Error::NotStorable(text())),
            DOCKER_VM => Err(Error::DockerVm(text())),
            _ => Err(Error::Invalid(text())),
        }
    }
}

/// A text that C lends, for as long as the handle is borrowed.
///
/// # Safety
/// `text` is NULL or a NUL-terminated text that nothing changes during `'a`.
unsafe fn borrowed<'a>(text: *const c_char) -> Option<&'a str> {
    // SAFETY: the caller's promise.
    let text = (!text.is_null()).then(|| unsafe { CStr::from_ptr(text) })?;
    // The YAML reader refuses a text that is not UTF-8, and what Rust sets is
    // a &str.
    Some(text.to_str().expect("the settings of a definition are UTF-8"))
}

/// An owned text of C. It can hold a secret, so its bytes are cleared before
/// they are released, and it does not show them in a debug output.
pub struct Text {
    text: NonNull<c_char>,
    length: usize,
}

// SAFETY: the text belongs to this value alone, and C keeps no thread's state.
unsafe impl Send for Text {}

impl Text {
    /// # Safety
    /// `text` is a NUL-terminated text of policy.h that the caller owns.
    unsafe fn take(text: *mut c_char) -> Option<Self> {
        let text = NonNull::new(text)?;
        // SAFETY: the caller's promise.
        let length = unsafe { CStr::from_ptr(text.as_ptr()) }.count_bytes();
        Some(Self { text, length })
    }

    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: `take` measured the text, and nothing changes it until drop.
        unsafe { std::slice::from_raw_parts(self.text.as_ptr().cast(), self.length) }
    }
}

impl fmt::Debug for Text {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Text({} bytes)", self.length)
    }
}

impl Drop for Text {
    fn drop(&mut self) {
        // SAFETY: owned, and not used after this.
        unsafe { hamn_policy_text_free(self.text.as_ptr()) }
    }
}

/// The value of a secret, which no debug output shows.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Secret<'a>(&'a str);

impl<'a> Secret<'a> {
    pub fn expose(self) -> &'a str {
        self.0
    }
}

impl fmt::Debug for Secret<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("***")
    }
}

/// A setting of the table `service_fields`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Field(i32);

/// The number of settings, `SERVICE_FIELDS` of C, which a test compares: a
/// field's bit is `1 << index`, below this.
pub const FIELDS: u32 = 28;

impl Field {
    /// The setting of a key below `spec`, such as `image.build.context`, or of
    /// config.yaml, such as `stored.imageId`.
    pub fn named(key: &str) -> Option<Self> {
        // SAFETY: C reads key.len() bytes and keeps nothing.
        let index = unsafe { hamn_policy_field(key.as_ptr().cast(), key.len()) };
        (index >= 0).then_some(Self(index))
    }

    /// Its bit in [`Definition::diff`].
    pub fn bit(self) -> u32 {
        1 << self.0
    }
}

/// The address of `listen`, which is always a loopback address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Listen {
    pub ipv6: bool,
    pub port: u16,
}

/// A valid definition. It holds the secrets of config.yaml, so it has no debug
/// output and cannot be serialized: [`Definition::json`] is what may be shown.
pub struct Definition(NonNull<RawDefinition>);

// SAFETY: C keeps no state outside the handle and does not care for the thread.
unsafe impl Send for Definition {}

impl Definition {
    /// Reads the file of `vm apply`.
    pub fn parse(host: Host, text: &[u8]) -> Result<Self, Error> {
        let mut definition = ptr::null_mut();
        let mut reason = Reason::new();
        // SAFETY: the lengths are those of the slices, and the two outputs are
        // valid for the writes of the call.
        let status = unsafe {
            hamn_policy_parse(host as i32, text.as_ptr().cast(), text.len(), &mut definition, reason.as_mut_ptr())
        };
        reason.result(status)?;
        NonNull::new(definition).map(Self).ok_or(Error::NoMemory)
    }

    /// Reads the config.yaml of service `name`.
    pub fn parse_stored(host: Host, name: &str, text: &[u8]) -> Result<Self, Error> {
        let mut definition = ptr::null_mut();
        let mut reason = Reason::new();
        // SAFETY: as in parse.
        let status = unsafe {
            hamn_policy_parse_stored(
                host as i32,
                name.as_ptr().cast(),
                name.len(),
                text.as_ptr().cast(),
                text.len(),
                &mut definition,
                reason.as_mut_ptr(),
            )
        };
        reason.result(status)?;
        NonNull::new(definition).map(Self).ok_or(Error::NoMemory)
    }

    fn raw(&self) -> *const RawDefinition {
        self.0.as_ptr()
    }

    /// The config.yaml of this definition, which must have its stored settings.
    pub fn text(&self) -> Result<Text, Error> {
        let mut text = ptr::null_mut();
        let mut length = 0;
        let mut reason = Reason::new();
        // SAFETY: the handle is valid, and the outputs are valid for writes.
        let status = unsafe { hamn_policy_definition_text(self.raw(), &mut text, &mut length, reason.as_mut_ptr()) };
        reason.result(status)?;
        // SAFETY: C gave the text to this call.
        unsafe { Text::take(text) }.ok_or(Error::NoMemory)
    }

    /// The settings that may be shown. The member `image.build.args` has its
    /// values, which only the build may see.
    pub fn json(&self) -> Result<Text, Error> {
        let mut text = ptr::null_mut();
        // SAFETY: the handle is valid, and C gives the text to this call.
        unsafe {
            hamn_policy_definition_json(self.raw(), &mut text);
            Text::take(text)
        }
        .ok_or(Error::NoMemory)
    }

    /// What differs in `after`, for a person or a program, without a value of
    /// env, args or a secret.
    pub fn changes(&self, after: &Self) -> Result<Text, Error> {
        let mut text = ptr::null_mut();
        // SAFETY: both handles are valid, and C gives the text to this call.
        unsafe {
            hamn_policy_changes_json(self.raw(), after.raw(), &mut text);
            Text::take(text)
        }
        .ok_or(Error::NoMemory)
    }

    /// The [`Field::bit`] of each setting that differs.
    pub fn diff(&self, after: &Self) -> u32 {
        // SAFETY: both handles are valid.
        unsafe { hamn_policy_diff(self.raw(), after.raw()) }
    }

    pub fn name(&self) -> &str {
        // SAFETY: a name is part of the handle, which `&self` keeps.
        unsafe { borrowed(hamn_policy_name(self.raw())) }.unwrap_or_default()
    }

    /// A number that is set. `None` also for a field of another type.
    pub fn number(&self, field: Field) -> Option<u32> {
        let mut value = 0;
        // SAFETY: the handle is valid; C checks the index.
        let set = unsafe { hamn_policy_number(self.raw(), field.0, &mut value) };
        (set == 1).then_some(value)
    }

    /// A text or a word (`http`, `tcp`). `None` also for a field of another
    /// type.
    pub fn string(&self, field: Field) -> Option<&str> {
        // SAFETY: C lends the text until the handle changes, which needs
        // `&mut self`.
        unsafe { borrowed(hamn_policy_text(self.raw(), field.0)) }
    }

    /// The entries of a list, or of a map with their names. Empty for a field
    /// of another type and for `stored.secrets`.
    pub fn entries(&self, field: Field) -> impl Iterator<Item = (Option<&str>, &str)> {
        // SAFETY: the handle is valid; C checks the index.
        let count = unsafe { hamn_policy_count(self.raw(), field.0) };
        (0..count).filter_map(move |index| {
            let (mut name, mut value) = (ptr::null(), ptr::null());
            // SAFETY: as in string; both are NULL or texts of the handle.
            unsafe {
                hamn_policy_item(self.raw(), field.0, index, &mut name, &mut value);
                Some((borrowed(name), borrowed(value)?))
            }
        })
    }

    /// The value of a name in `secretEnv`, the only way to it.
    pub fn secret(&self, name: &str) -> Option<Secret<'_>> {
        // SAFETY: as in string; C reads name.len() bytes and keeps nothing.
        unsafe { borrowed(hamn_policy_secret(self.raw(), name.as_ptr().cast(), name.len())) }.map(Secret)
    }

    pub fn listen(&self) -> Option<Listen> {
        let (mut ipv6, mut port) = (0, 0);
        // SAFETY: the handle and both outputs are valid.
        let set = unsafe { hamn_policy_listen(self.raw(), &mut ipv6, &mut port) };
        (set == 1).then_some(Listen { ipv6: ipv6 == 1, port })
    }

    /// Sets `image.build.context`, `image.build.dockerfile`, `stored.imageId`
    /// or `stored.rootDisk`; every other field is refused.
    pub fn set(&mut self, field: Field, text: &str) -> Result<(), Error> {
        let mut reason = Reason::new();
        // SAFETY: `&mut self` ends every borrow of what C releases here.
        let status = unsafe {
            hamn_policy_set_text(self.0.as_ptr(), field.0, text.as_ptr().cast(), text.len(), reason.as_mut_ptr())
        };
        reason.result(status)
    }

    pub fn set_secret(&mut self, name: &str, value: &str) -> Result<(), Error> {
        let mut reason = Reason::new();
        // SAFETY: as in set.
        let status = unsafe {
            hamn_policy_set_secret(
                self.0.as_ptr(),
                name.as_ptr().cast(),
                name.len(),
                value.as_ptr().cast(),
                value.len(),
                reason.as_mut_ptr(),
            )
        };
        reason.result(status)
    }
}

impl Drop for Definition {
    fn drop(&mut self) {
        // SAFETY: owned, and not used after this.
        unsafe { hamn_policy_definition_free(self.0.as_ptr()) }
    }
}

/// Every service of one HOME, for the rules between them.
pub struct Set(NonNull<RawSet>);

// SAFETY: as for Definition.
unsafe impl Send for Set {}

type SetQuestion =
    unsafe extern "C" fn(*const RawSet, *const c_char, usize, *mut *mut RawNames, *mut c_char) -> i32;

impl Set {
    pub fn new() -> Result<Self, Error> {
        // SAFETY: no argument.
        NonNull::new(unsafe { hamn_policy_set_new() }).map(Self).ok_or(Error::NoMemory)
    }

    /// Fails with an empty reason for a second entry of a name.
    pub fn add(&mut self, definition: Definition) -> Result<(), Error> {
        let raw = definition.0.as_ptr();
        std::mem::forget(definition);
        // SAFETY: C takes the handle, also when it fails, so its drop must not
        // run as well.
        Reason::new().result(unsafe { hamn_policy_set_add(self.0.as_ptr(), raw) })
    }

    /// A service that is there and cannot be read, and why. Nothing is
    /// registered beside it until it can.
    pub fn add_unreadable(&mut self, name: &str, why: &str) -> Result<(), Error> {
        // SAFETY: C copies the bytes of the given lengths.
        Reason::new().result(unsafe {
            hamn_policy_set_add_unreadable(
                self.0.as_ptr(),
                name.as_ptr().cast(),
                name.len(),
                why.as_ptr().cast(),
                why.len(),
            )
        })
    }

    /// A deleted service whose folder is left.
    pub fn add_deleted(&mut self, name: &str) -> Result<(), Error> {
        // SAFETY: as in add_unreadable.
        Reason::new().result(unsafe { hamn_policy_set_add_deleted(self.0.as_ptr(), name.as_ptr().cast(), name.len()) })
    }

    /// Whether `candidate` may be registered beside the others; an entry of its
    /// name is what it replaces.
    pub fn check(&self, candidate: &Definition) -> Result<(), Error> {
        let mut reason = Reason::new();
        // SAFETY: both handles are valid.
        let status = unsafe { hamn_policy_set_check(self.0.as_ptr(), candidate.raw(), reason.as_mut_ptr()) };
        reason.result(status)
    }

    fn names(&self, question: SetQuestion, name: &str) -> Result<Vec<String>, Error> {
        let mut names = ptr::null_mut();
        let mut reason = Reason::new();
        // SAFETY: the handle is valid, the length is that of name, and what C
        // gives is released below, after its texts are copied.
        unsafe {
            let status =
                question(self.0.as_ptr(), name.as_ptr().cast(), name.len(), &mut names, reason.as_mut_ptr());
            reason.result(status)?;
            let found = (0..hamn_policy_names_count(names))
                .filter_map(|index| borrowed(hamn_policy_names_at(names, index)).map(str::to_owned))
                .collect();
            hamn_policy_names_free(names);
            Ok(found)
        }
    }

    /// What `name` connects to, directly or through others, in the order in
    /// which they start.
    pub fn targets(&self, name: &str) -> Result<Vec<String>, Error> {
        self.names(hamn_policy_set_targets, name)
    }

    /// The services that connect to `name`.
    pub fn users(&self, name: &str) -> Result<Vec<String>, Error> {
        self.names(hamn_policy_set_users, name)
    }
}

impl Drop for Set {
    fn drop(&mut self) {
        // SAFETY: owned, and not used after this.
        unsafe { hamn_policy_set_free(self.0.as_ptr()) }
    }
}

/// The JSON of `vm schema`.
pub fn schema(host: Host) -> Result<Text, Error> {
    let mut text = ptr::null_mut();
    // SAFETY: C gives the text to this call.
    unsafe {
        Reason::new().result(hamn_policy_schema(host as i32, &mut text))?;
        Text::take(text)
    }
    .ok_or(Error::NoMemory)
}

/// The pressure of a host's memory, with the numbers of policy.h.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Pressure {
    Normal = 1,
    Warn = 2,
    Critical = 4,
}

/// What a host draws its power from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Power {
    Ac = 0,
    Battery = 1,
    Ups = 2,
}

/// The host at one moment. `None` is a value that could not be read, and
/// refuses the start when a limit needs it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Snapshot {
    pub pressure: Option<Pressure>,
    pub total_memory_mib: Option<u64>,
    /// What the running services and VMs may use.
    pub running_memory_mib: Option<u64>,
    /// The load of one minute, not of one CPU.
    pub load: Option<f64>,
    pub logical_cpus: Option<u32>,
    pub power: Option<Power>,
    pub battery: Option<Battery>,
}

/// The internal battery of a host that has been looked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Battery {
    Missing,
    /// 0 to 100. A larger number counts as one that could not be read.
    Percent(u8),
}

/// `struct hamn_policy_snapshot`.
#[repr(C)]
struct RawSnapshot {
    total_memory_mib: u64,
    running_memory_mib: u64,
    load_1m: f64,
    unread: u32,
    pressure: u32,
    logical_cpus: u32,
    power: u32,
    battery_percent: i32,
    reserved: u32,
}

impl From<&Snapshot> for RawSnapshot {
    fn from(host: &Snapshot) -> Self {
        // The bits of HAMN_POLICY_ITEM_*, in their order.
        let missing = [
            host.pressure.is_none(),
            host.total_memory_mib.is_none(),
            host.running_memory_mib.is_none(),
            host.load.is_none(),
            host.logical_cpus.is_none(),
            host.power.is_none(),
            host.battery.is_none(),
        ];
        let unread = missing.iter().enumerate().fold(0, |bits, (index, missing)| bits | u32::from(*missing) << index);
        Self {
            total_memory_mib: host.total_memory_mib.unwrap_or_default(),
            running_memory_mib: host.running_memory_mib.unwrap_or_default(),
            load_1m: host.load.unwrap_or_default(),
            unread,
            pressure: host.pressure.map_or(0, |pressure| pressure as u32),
            logical_cpus: host.logical_cpus.unwrap_or_default(),
            power: host.power.map_or(0, |power| power as u32),
            battery_percent: match host.battery {
                Some(Battery::Percent(percent)) => i32::from(percent),
                Some(Battery::Missing) | None => -1,
            },
            reserved: 0,
        }
    }
}

/// The texts of the variables `HAMN_ADMISSION_*`; `None` or "" is the default.
#[derive(Clone, Copy, Default)]
pub struct Settings<'a> {
    pub memory_reserve_mib: Option<&'a CStr>,
    pub memory_pressure: Option<&'a CStr>,
    pub max_load_per_cpu: Option<&'a CStr>,
    pub min_battery_percent: Option<&'a CStr>,
}

/// `struct hamn_policy_settings`.
#[repr(C)]
struct RawSettings {
    memory_reserve_mib: *const c_char,
    memory_pressure: *const c_char,
    max_load_per_cpu: *const c_char,
    min_battery_percent: *const c_char,
}

/// `struct hamn_policy_limits`: what the settings of a user mean. Only
/// [`Limits::parse`] makes one, since C has the defaults; there is no `Default`
/// here, whose zeros would refuse every start.
#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(C)]
pub struct Limits {
    memory_reserve_mib: u64,
    max_load_per_cpu: f64,
    refused_pressure: u32,
    min_battery_percent: u32,
}

impl Limits {
    /// The reason of a refused setting names its variable.
    pub fn parse(settings: Settings<'_>) -> Result<Self, Error> {
        let raw = |text: Option<&CStr>| text.map_or(ptr::null(), CStr::as_ptr);
        let settings = RawSettings {
            memory_reserve_mib: raw(settings.memory_reserve_mib),
            memory_pressure: raw(settings.memory_pressure),
            max_load_per_cpu: raw(settings.max_load_per_cpu),
            min_battery_percent: raw(settings.min_battery_percent),
        };
        // C writes over all of it.
        let mut limits =
            Self { memory_reserve_mib: 0, max_load_per_cpu: 0.0, refused_pressure: 0, min_battery_percent: 0 };
        let mut reason = Reason::new();
        // SAFETY: each text is NULL or outlives the call, and both outputs are
        // valid for writes.
        let status = unsafe { hamn_policy_admission_limits(&settings, &mut limits, reason.as_mut_ptr()) };
        reason.result(status).map(|()| limits)
    }

    /// For the answer of a refusal.
    pub fn memory_reserve_mib(&self) -> u64 {
        self.memory_reserve_mib
    }

    /// The others, for [`limits::unmeasured`] and for the answer of a refusal.
    pub fn measured(&self) -> limits::Limits {
        limits::Limits {
            refuses_at_warn: self.refused_pressure == Pressure::Warn as u32,
            max_load_per_cpu: self.max_load_per_cpu,
            min_battery_percent: self.min_battery_percent,
        }
    }

    /// Every reason against starting a service of `memory_mib` on `host`, as
    /// the words of a result (`memory`); empty when it may start.
    pub fn refusals(&self, host: &Snapshot, memory_mib: u32) -> Vec<&'static str> {
        // SAFETY: both structs are valid and laid out as policy.h has them.
        let refused = unsafe { hamn_policy_admission_decide(&host.into(), memory_mib, self) };
        (0..u32::BITS)
            .map(|index| refused & 1 << index)
            .filter(|bit| *bit != 0)
            // SAFETY: the words are static.
            .map(|bit| unsafe { borrowed(hamn_policy_admission_code(bit)) }.expect("a word for each reason"))
            .collect()
    }
}

/// An enum of `host/service/machine.h` with the numbers of C. The names are
/// those of C, and a test compares each with `hamn_policy_machine_name`.
macro_rules! numbered {
    ($(#[$note:meta])* $name:ident { $($value:ident = $text:literal,)+ }) => {
        $(#[$note])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(u32)]
        pub enum $name { $($value,)+ }

        impl $name {
            const ALL: &'static [Self] = &[$(Self::$value,)+];
            #[cfg(test)]
            const NAMES: &'static [&'static str] = &[$($text,)+];

            #[allow(dead_code, reason = "an event only goes to C")]
            fn from_c(number: u32) -> Option<Self> {
                Self::ALL.get(number as usize).copied()
            }
        }
    };
}

numbered! {
    /// `enum service_event_type`, whose comments say when each is reported.
    EventType {
        Start = "START",
        Locked = "LOCKED",
        Prepared = "PREPARED",
        Admitted = "ADMITTED",
        Refused = "REFUSED",
        StepFailed = "STEP_FAILED",
        GuestConnected = "GUEST_CONNECTED",
        GuestReady = "GUEST_READY",
        GuestFailed = "GUEST_FAILED",
        GuestPanic = "GUEST_PANIC",
        GuestExited = "GUEST_EXITED",
        VmOff = "VM_OFF",
        ConnectionWaiting = "CONNECTION_WAITING",
        BacklogEmpty = "BACKLOG_EMPTY",
        ConnectionOpened = "CONNECTION_OPENED",
        ConnectionClosed = "CONNECTION_CLOSED",
        TargetWaitBegin = "TARGET_WAIT_BEGIN",
        TargetWaitEnd = "TARGET_WAIT_END",
        Stop = "STOP",
        Timer = "TIMER",
    }
}

numbered! {
    /// `enum service_action`, whose comments say what to do and to answer.
    Action {
        AcquireLock = "ACQUIRE_LOCK",
        ReleaseLock = "RELEASE_LOCK",
        Prepare = "PREPARE",
        Admit = "ADMIT",
        StartVm = "START_VM",
        ConfigureGuest = "CONFIGURE_GUEST",
        StopGuest = "STOP_GUEST",
        ForceStop = "FORCE_STOP",
        ReleaseVm = "RELEASE_VM",
        Record = "RECORD",
        CheckBacklog = "CHECK_BACKLOG",
        FailWaiting = "FAIL_WAITING",
        Exit = "EXIT",
    }
}

numbered! {
    /// `enum service_listen`: what to do with new connections.
    Listening {
        Leave = "LEAVE",
        Watch = "WATCH",
        Accept = "ACCEPT",
    }
}

numbered! {
    /// `enum service_result`.
    Outcome {
        None = "NONE",
        Ready = "READY",
        Refused = "REFUSED",
        Failed = "FAILED",
    }
}

numbered! {
    /// `enum service_reason`.
    FailureReason {
        None = "NONE",
        Lock = "LOCK",
        Prepare = "PREPARE",
        Admission = "ADMISSION",
        Backoff = "BACKOFF",
        Vm = "VM",
        Guest = "GUEST",
        Panic = "PANIC",
        NotReady = "NOT_READY",
        Exited = "EXITED",
    }
}

numbered! {
    /// `enum service_state`.
    State {
        New = "NEW",
        Locking = "LOCKING",
        Preparing = "PREPARING",
        Admitting = "ADMITTING",
        Booting = "BOOTING",
        Configured = "CONFIGURED",
        Running = "RUNNING",
        Checking = "CHECKING",
        Stopping = "STOPPING",
        Holding = "HOLDING",
        Done = "DONE",
    }
}

/// `struct hamn_policy_machine_limits`; each is explained in machine.h.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct MachineLimits {
    pub lock_wait_ms: u64,
    pub ready_ms: u64,
    pub stop_ms: u64,
    pub force_stop_ms: u64,
    pub hold_ms: u64,
}

/// `struct hamn_policy_event`.
#[repr(C)]
struct RawEvent {
    idle_ms: u64,
    failure_age_ms: i64,
    kind: u32,
    failures: u32,
}

const ACTIONS_MAX: usize = 4;
const NO_DEADLINE: u64 = u64::MAX;

/// `struct hamn_policy_output`.
#[derive(Default)]
#[repr(C)]
struct RawOutput {
    deadline_ms: u64,
    retry_after_ms: u64,
    actions: [u32; ACTIONS_MAX],
    action_count: u32,
    listen: u32,
    deadline_is_awake: u32,
    result: u32,
    reason: u32,
    failures_changed: u32,
    failures: u32,
    state: u32,
    open_connections: u32,
    reserved: u32,
}

/// One event for the machine. The three values count only for the event that
/// carries them: `idle_ms` for `Prepared`, the other two for `Locked`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event {
    pub kind: EventType,
    /// 0: the service never sleeps.
    pub idle_ms: u64,
    pub failures: u32,
    pub failure_age_ms: i64,
}

impl From<EventType> for Event {
    fn from(kind: EventType) -> Self {
        Self { kind, idle_ms: 0, failures: 0, failure_age_ms: 0 }
    }
}

/// Both clocks in milliseconds, as `struct service_time` has them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Time {
    pub elapsed_ms: u64,
    pub awake_ms: u64,
}

/// When to report `EventType::Timer`, and by which clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Deadline {
    Elapsed(u64),
    Awake(u64),
}

/// What the machine asks for, as `struct service_output` has it.
#[derive(Debug, PartialEq, Eq)]
pub struct Output {
    pub actions: Vec<Action>,
    pub listen: Listening,
    pub deadline: Option<Deadline>,
    pub outcome: Outcome,
    pub reason: FailureReason,
    /// `Some(n)`: store n failures in a row. `None`: the history stays.
    pub failures: Option<u32>,
    pub retry_after_ms: u64,
    pub state: State,
    pub open_connections: u32,
}

/// The life of one service: `host/service/machine.h` has the duties of who
/// drives it.
pub struct Machine(NonNull<RawMachine>);

// SAFETY: as for Definition.
unsafe impl Send for Machine {}

impl Machine {
    /// `None` takes the limits of machine.h.
    pub fn new(limits: Option<&MachineLimits>) -> Result<Self, Error> {
        let limits = limits.map_or(ptr::null(), ptr::from_ref);
        // SAFETY: NULL, or limits that live through the call.
        NonNull::new(unsafe { hamn_policy_machine_new(limits) }).map(Self).ok_or(Error::NoMemory)
    }

    pub fn step(&mut self, event: Event, now: Time) -> Output {
        let raw = RawEvent {
            idle_ms: event.idle_ms,
            failure_age_ms: event.failure_age_ms,
            kind: event.kind as u32,
            failures: event.failures,
        };
        let mut output = RawOutput::default();
        // SAFETY: the handle, the event and the output are valid, and their
        // layouts are those of policy.h (the layout test).
        let status =
            unsafe { hamn_policy_machine_step(self.0.as_ptr(), &raw, now.elapsed_ms, now.awake_ms, &mut output) };
        // The types here have no value that C does not know, and the names test
        // compares them, so neither side can meet a number without a meaning.
        assert_eq!(status, OK, "an event of machine.h");
        output.decode().expect("a value of machine.h")
    }
}

impl RawOutput {
    fn decode(&self) -> Option<Output> {
        let actions = self.actions.get(..self.action_count as usize)?;
        Some(Output {
            actions: actions.iter().map(|number| Action::from_c(*number)).collect::<Option<_>>()?,
            listen: Listening::from_c(self.listen)?,
            deadline: (self.deadline_ms != NO_DEADLINE).then_some(match self.deadline_is_awake {
                0 => Deadline::Elapsed(self.deadline_ms),
                _ => Deadline::Awake(self.deadline_ms),
            }),
            outcome: Outcome::from_c(self.result)?,
            reason: FailureReason::from_c(self.reason)?,
            failures: (self.failures_changed != 0).then_some(self.failures),
            retry_after_ms: self.retry_after_ms,
            state: State::from_c(self.state)?,
            open_connections: self.open_connections,
        })
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        // SAFETY: owned, and not used after this.
        unsafe { hamn_policy_machine_free(self.0.as_ptr()) }
    }
}

/// `NULL` past the last value of a kind, or for an unknown kind.
#[cfg(test)]
fn machine_name(kind: &str, index: u32) -> Option<&'static str> {
    let kind = std::ffi::CString::new(kind).ok()?;
    // SAFETY: the names are static.
    unsafe { borrowed(hamn_policy_machine_name(kind.as_ptr(), index)) }
}

/// The size of a struct of policy.h and the offsets of its members.
#[cfg(test)]
fn layout(which: u32) -> Vec<usize> {
    let mut values = vec![0; 32];
    // SAFETY: C writes at most the given number of values.
    let count = unsafe { hamn_policy_layout(which, values.as_mut_ptr(), values.len()) };
    values.truncate(count);
    values
}

/// A handle of C: no value of it exists here, only pointers to it.
macro_rules! handle {
    ($($name:ident)+) => {
        $(#[repr(C)]
        struct $name {
            private: [u8; 0],
            not_send: PhantomData<*mut u8>,
        })+
    };
}
handle! { RawDefinition RawNames RawSet RawMachine }

unsafe extern "C" {
    fn hamn_policy_parse(
        host: i32,
        text: *const c_char,
        length: usize,
        definition: *mut *mut RawDefinition,
        reason: *mut c_char,
    ) -> i32;
    fn hamn_policy_parse_stored(
        host: i32,
        name: *const c_char,
        name_length: usize,
        text: *const c_char,
        length: usize,
        definition: *mut *mut RawDefinition,
        reason: *mut c_char,
    ) -> i32;
    fn hamn_policy_definition_free(definition: *mut RawDefinition);
    fn hamn_policy_definition_text(
        definition: *const RawDefinition,
        text: *mut *mut c_char,
        length: *mut usize,
        reason: *mut c_char,
    ) -> i32;
    fn hamn_policy_definition_json(definition: *const RawDefinition, text: *mut *mut c_char) -> i32;
    fn hamn_policy_changes_json(
        before: *const RawDefinition,
        after: *const RawDefinition,
        text: *mut *mut c_char,
    ) -> i32;
    fn hamn_policy_text_free(text: *mut c_char);
    fn hamn_policy_field(key: *const c_char, length: usize) -> i32;
    fn hamn_policy_diff(before: *const RawDefinition, after: *const RawDefinition) -> u32;
    fn hamn_policy_name(definition: *const RawDefinition) -> *const c_char;
    fn hamn_policy_number(definition: *const RawDefinition, field: i32, value: *mut u32) -> i32;
    fn hamn_policy_text(definition: *const RawDefinition, field: i32) -> *const c_char;
    fn hamn_policy_count(definition: *const RawDefinition, field: i32) -> usize;
    fn hamn_policy_item(
        definition: *const RawDefinition,
        field: i32,
        index: usize,
        name: *mut *const c_char,
        value: *mut *const c_char,
    ) -> i32;
    fn hamn_policy_secret(definition: *const RawDefinition, name: *const c_char, length: usize) -> *const c_char;
    fn hamn_policy_listen(definition: *const RawDefinition, is_ipv6: *mut i32, port: *mut u16) -> i32;
    fn hamn_policy_set_text(
        definition: *mut RawDefinition,
        field: i32,
        text: *const c_char,
        length: usize,
        reason: *mut c_char,
    ) -> i32;
    fn hamn_policy_set_secret(
        definition: *mut RawDefinition,
        name: *const c_char,
        name_length: usize,
        value: *const c_char,
        length: usize,
        reason: *mut c_char,
    ) -> i32;
    fn hamn_policy_names_count(names: *const RawNames) -> usize;
    fn hamn_policy_names_at(names: *const RawNames, index: usize) -> *const c_char;
    fn hamn_policy_names_free(names: *mut RawNames);
    fn hamn_policy_set_new() -> *mut RawSet;
    fn hamn_policy_set_free(set: *mut RawSet);
    fn hamn_policy_set_add(set: *mut RawSet, definition: *mut RawDefinition) -> i32;
    fn hamn_policy_set_add_unreadable(
        set: *mut RawSet,
        name: *const c_char,
        name_length: usize,
        why: *const c_char,
        why_length: usize,
    ) -> i32;
    fn hamn_policy_set_add_deleted(set: *mut RawSet, name: *const c_char, name_length: usize) -> i32;
    fn hamn_policy_set_check(set: *const RawSet, candidate: *const RawDefinition, reason: *mut c_char) -> i32;
    fn hamn_policy_set_targets(
        set: *const RawSet,
        name: *const c_char,
        length: usize,
        names: *mut *mut RawNames,
        reason: *mut c_char,
    ) -> i32;
    fn hamn_policy_set_users(
        set: *const RawSet,
        name: *const c_char,
        length: usize,
        names: *mut *mut RawNames,
        reason: *mut c_char,
    ) -> i32;
    fn hamn_policy_schema(host: i32, text: *mut *mut c_char) -> i32;
    fn hamn_policy_admission_limits(settings: *const RawSettings, limits: *mut Limits, reason: *mut c_char) -> i32;
    fn hamn_policy_admission_decide(snapshot: *const RawSnapshot, memory_mib: u32, limits: *const Limits) -> u32;
    fn hamn_policy_admission_code(bit: u32) -> *const c_char;
    fn hamn_policy_machine_new(limits: *const MachineLimits) -> *mut RawMachine;
    fn hamn_policy_machine_free(machine: *mut RawMachine);
    fn hamn_policy_machine_step(
        machine: *mut RawMachine,
        event: *const RawEvent,
        elapsed_ms: u64,
        awake_ms: u64,
        output: *mut RawOutput,
    ) -> i32;
    #[cfg(test)]
    fn hamn_policy_machine_name(kind: *const c_char, index: u32) -> *const c_char;
    #[cfg(test)]
    fn hamn_policy_layout(which: u32, values: *mut usize, cap: usize) -> usize;
}
