//! What Windows starts when the user logs in (requirement 15.5): a value of the
//! Run key of this user, which needs no administrator. It is there for as long
//! as a service with `atLogin` is open. On Linux systemd does this.
use super::{
    store::{OpenList, Store},
    wsl,
};
#[cfg(windows)]
use crate::model::{Failure, Result};
use std::path::Path;

/// Windows does not start a longer line of the Run key, and tells nobody.
const LONGEST: usize = 260;

/// `None`: no path that Windows would start.
fn line(program: &Path) -> Option<String> {
    let program = wsl::plain(program).filter(|program| !program.is_empty())?;
    let line = format!("\"{program}\" service-host --login");
    (line.encode_utf16().count() <= LONGEST).then_some(line)
}
/// Whether something of the list is to be opened at the login; `None` when a
/// definition that decides it cannot be read.
pub fn is_wanted(store: &Store, list: &OpenList) -> Option<bool> {
    let each: Vec<_> = list.open.keys().map(|name| opens(store, name)).collect();
    if each.contains(&Some(true)) { Some(true) } else { (!each.contains(&None)).then_some(false) }
}
/// `atLogin` of the definition, `None` for one that cannot be read.
pub fn opens(store: &Store, name: &str) -> Option<bool> {
    let spec = store.service(name).and_then(|service| service.spec()).ok()?;
    Some(spec.is_some_and(|spec| spec.at_login))
}
fn name(store: &Store) -> String {
    format!("hamn-{}-service-host", store.home)
}

/// Makes the entry, or changes it to this program.
#[cfg(windows)]
pub fn set(store: &Store, program: &Path) -> Result<()> {
    let failed = |why: String| Failure::new("operationFailed", format!("atLogin: {why}"));
    let line = line(program).ok_or_else(|| {
        failed(format!("Windows starts no program with a path as long as {}", program.display()))
    })?;
    if registry::get(registry::RUN, &name(store)).as_ref() == Some(&line) {
        return Ok(());
    }
    registry::set(registry::RUN, &name(store), &line)
        .map_err(|error| failed(format!("cannot write the Run key of this user: {error}")))
}
/// One that is left starts a process that finds nothing to open, and ends.
#[cfg(windows)]
pub fn clear(store: &Store) {
    registry::remove(registry::RUN, &name(store));
}
#[cfg(windows)]
pub fn is_set(store: &Store) -> bool {
    registry::get(registry::RUN, &name(store)).is_some()
}

/// Text values under HKEY_CURRENT_USER.
#[cfg(windows)]
mod registry {
    use std::{io, ptr::null_mut};
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
    };

    /// A test must not change what starts at the login of who runs it.
    pub const RUN: &str = if cfg!(test) {
        r"Software\Hamn tests\Run"
    } else {
        r"Software\Microsoft\Windows\CurrentVersion\Run"
    };

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }
    /// `None` also for one that cannot be read, or is longer than any of ours.
    pub fn get(key: &str, name: &str) -> Option<String> {
        let mut text = [0u16; 2 * super::LONGEST];
        let mut bytes = size_of_val(&text) as u32;
        // SAFETY: the names end with a NUL, and `bytes` is the size of `text`.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                wide(key).as_ptr(),
                wide(name).as_ptr(),
                RRF_RT_REG_SZ,
                null_mut(),
                text.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        // The end that it writes is counted.
        let text = text.get(..(bytes as usize / 2).checked_sub(1)?)?;
        (status == 0).then(|| String::from_utf16_lossy(text))
    }
    pub fn set(key: &str, name: &str, value: &str) -> io::Result<()> {
        let value = wide(value);
        // SAFETY: the names end with a NUL, and the size is that of `value`.
        let status = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                wide(key).as_ptr(),
                wide(name).as_ptr(),
                REG_SZ,
                value.as_ptr().cast(),
                size_of_val(&value[..]) as u32,
            )
        };
        if status == 0 { Ok(()) } else { Err(io::Error::from_raw_os_error(status as i32)) }
    }
    pub fn remove(key: &str, name: &str) {
        // SAFETY: the names end with a NUL.
        unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, wide(key).as_ptr(), wide(name).as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::store::TestHome;

    #[test]
    fn the_line_of_the_login_is_one_that_windows_starts() {
        let started = |program: &str| line(Path::new(program));
        let hamn = "\"C:\\Users\\Ada L\\hamn.exe\" service-host --login";
        assert_eq!(started(r"C:\Users\Ada L\hamn.exe").unwrap(), hamn);
        assert_eq!(started(r"\\?\C:\Users\Ada L\hamn.exe").unwrap(), hamn);
        // 23 characters are the quotes and the arguments.
        let long = |length: usize| format!("C:\\{}", "ä".repeat(length - 3));
        assert_eq!(started(&long(237)).unwrap().encode_utf16().count(), 260);
        assert_eq!(started(&long(238)), None);
        assert_eq!(started(r"\\?\Volume{1}\hamn.exe"), None);
        assert_eq!(started(""), None, "the path of this program is not known");
    }

    #[test]
    fn an_entry_is_for_an_open_service_with_at_login() {
        let home = TestHome::new("login-key");
        let store = &home.store;
        home.add("web", TestHome::CONFIG);
        home.add("login", &TestHome::CONFIG.replace("cpus: 1\n", "cpus: 1\natLogin: true\n"));
        home.add("broken", "no definition");
        for (open, wanted) in [
            (&[][..], Some(false)),
            (&["web"], Some(false)),
            (&["web", "login"], Some(true)),
            (&["login", "broken"], Some(true)),
            // Nobody asked for one, and nobody took it back.
            (&["web", "broken"], None),
            // Deleted since.
            (&["gone"], Some(false)),
        ] {
            let mut list = OpenList::default();
            list.open.extend(open.iter().map(|name| (name.to_string(), Default::default())));
            assert_eq!(is_wanted(store, &list), wanted, "{open:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_has_the_entry_and_loses_it() {
        let home = TestHome::new("run-key");
        let store = &home.store;
        assert!(!is_set(store));
        clear(store);
        for program in [r"C:\old\hamn.exe", r"C:\neü\hamn.exe"] {
            set(store, Path::new(program)).unwrap();
            assert_eq!(registry::get(registry::RUN, &name(store)), line(Path::new(program)));
        }
        let failure = set(store, Path::new(&format!("C:\\{}", "a".repeat(300)))).unwrap_err();
        assert!(failure.message.contains("path"), "{}", failure.message);
        assert!(is_set(store), "the one before is left");
        clear(store);
        assert!(!is_set(store));
    }
}
