use crate::settings::SettingsState;
use std::{
    ffi::{OsStr, OsString},
    io,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    ptr,
};

pub const BOOTSTRAP_ARG: &str = "--initialize-autostart";
pub const UNINSTALL_ARG: &str = "--remove-autostart";
type Entry = (&'static str, &'static str);
const ENTRY_NAME: &str = "AI配置管理器";
const RUN: Entry = (r"Software\Microsoft\Windows\CurrentVersion\Run", ENTRY_NAME);
const APPROVAL: Entry = (
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run",
    ENTRY_NAME,
);
const APPROVAL32: Entry = (
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run32",
    ENTRY_NAME,
);
const REMOVED_RUN: Entry = (r"Software\aiconfig\AI配置管理器", "RemovedAutostartRun");
const ACTIVE_SETUP: &str =
    r"Software\Microsoft\Active Setup\Installed Components\{21C05686-AC90-4B8D-BCD1-3DF43BD7479B}";
const ENABLED: [u8; 12] = [2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

pub fn initialize(preferences: &mut SettingsState) -> io::Result<()> {
    reconcile_registration(&mut Windows, preferences)
}

fn reconcile_registration(
    registry: &mut impl Registry,
    preferences: &mut SettingsState,
) -> io::Result<()> {
    if preferences.blocked.is_some() {
        return Ok(());
    }
    let removed = registry
        .read(HKEY_CURRENT_USER, REMOVED_RUN, RRF_RT_REG_DWORD)?
        .as_deref()
        == Some(&1u32.to_le_bytes());
    let registration = Registration::read(registry)?;
    if registration.command.is_some() || !preferences.settings.autostart_default_applied || removed
    {
        registration.apply(registry)?;
    }
    preferences
        .record_autostart_choice()
        .map_err(io::Error::other)?;
    if removed {
        registry.delete(REMOVED_RUN)?;
    }
    Ok(())
}

pub fn uninstall() -> io::Result<()> {
    // WiX invokes the installed binary before removing its files and registry keys.
    let removal = remove_installed_run(&mut Windows, &std::env::current_exe()?);
    removal.and(clear_active_setup())
}

fn remove_installed_run(registry: &mut impl Registry, executable: &Path) -> io::Result<()> {
    let command = registry.read(HKEY_CURRENT_USER, RUN, RRF_RT_REG_SZ)?;
    if command == Some(run_command(executable)?) && registry.delete(RUN)? {
        registry.write(REMOVED_RUN, REG_DWORD, &1u32.to_le_bytes())?;
    } else {
        registry.delete(REMOVED_RUN)?;
    }
    Ok(())
}

pub fn is_enabled() -> io::Result<bool> {
    Ok(Registration::read(&Windows)?.enabled())
}

pub fn set_enabled(enabled: bool) -> io::Result<()> {
    set_registration(&mut Windows, enabled)
}

fn set_registration(registry: &mut impl Registry, enabled: bool) -> io::Result<()> {
    registry.delete(REMOVED_RUN)?;
    if enabled {
        registry.write(RUN, REG_SZ, &expected_run_command(registry)?)?;
        registry.write(APPROVAL, REG_BINARY, &ENABLED)
    } else {
        // Keep the opt-out in Windows even if the preferences file cannot be saved.
        let mut approval = [0; 12];
        approval[0] = 3;
        // Windows FILETIME counts 100 ns intervals since 1601-01-01 UTC.
        let since_unix_epoch = std::time::UNIX_EPOCH.elapsed().map_err(io::Error::other)?;
        let filetime = (since_unix_epoch.as_nanos() / 100) as u64 + 116_444_736_000_000_000;
        approval[4..].copy_from_slice(&filetime.to_le_bytes());
        registry.write(APPROVAL, REG_BINARY, &approval)?;
        registry.delete(RUN).map(|_| ())
    }
}

// Active Setup runs in the signing-in user's session, independent of the account
// that elevated the installer. Resolve the same Roaming AppData folder as Tauri.
pub fn provision(identifier: &str) -> io::Result<()> {
    let mut folder = [0; 260];
    // 0x1a is CSIDL_APPDATA. A null token selects the current user.
    let result = unsafe { SHGetFolderPathW(0, 0x1a, 0, 0, folder.as_mut_ptr()) };
    if result < 0 {
        return Err(io::Error::other("Could not resolve Roaming AppData"));
    }
    let length = folder
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(folder.len());
    let path = PathBuf::from(OsString::from_wide(&folder[..length]));
    initialize(&mut SettingsState::load(
        path.join(identifier).join("settings.json"),
    ))
}

struct Registration {
    command: Option<Vec<u8>>,
    expected: Vec<u8>,
    approved: Option<bool>,
}

impl Registration {
    fn read(registry: &impl Registry) -> io::Result<Self> {
        Ok(Self {
            command: registry.read(HKEY_CURRENT_USER, RUN, RRF_RT_REG_SZ)?,
            expected: expected_run_command(registry)?,
            approved: registry
                .read(HKEY_CURRENT_USER, APPROVAL, RRF_RT_REG_BINARY)?
                .as_deref()
                .map(approval_allows)
                .transpose()?,
        })
    }

    fn enabled(&self) -> bool {
        self.approved != Some(false) && self.command.as_ref() == Some(&self.expected)
    }

    fn apply(&self, registry: &mut impl Registry) -> io::Result<()> {
        // A current user's explicit choice takes precedence over legacy machine entries.
        if self.approved.is_none() {
            if let Some(disabled) = legacy_opt_out(registry)? {
                return registry.write(APPROVAL, REG_BINARY, &disabled);
            }
        }
        if self.approved != Some(false) && !self.enabled() {
            registry.write(RUN, REG_SZ, &self.expected)?;
            if !Self::read(registry)?.enabled() {
                return Err(io::Error::other("Windows did not enable the startup entry"));
            }
        }
        Ok(())
    }
}

fn legacy_opt_out(registry: &impl Registry) -> io::Result<Option<Vec<u8>>> {
    for view in [RRF_SUBKEY_WOW6464KEY, RRF_SUBKEY_WOW6432KEY] {
        for entry in [APPROVAL, APPROVAL32] {
            if let Some(approval) =
                registry.read(HKEY_LOCAL_MACHINE, entry, RRF_RT_REG_BINARY | view)?
            {
                if !approval_allows(&approval)? {
                    return Ok(Some(approval));
                }
            }
        }
    }
    Ok(None)
}

fn approval_allows(approval: &[u8]) -> io::Result<bool> {
    match approval {
        [2 | 6, 0, 0, 0, _, _, _, _, _, _, _, _] => Ok(true),
        [3 | 7, 0, 0, 0, _, _, _, _, _, _, _, _] => Ok(false),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid startup approval",
        )),
    }
}

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain([0]).collect()
}

fn expected_run_command(registry: &impl Registry) -> io::Result<Vec<u8>> {
    let executable = match registry.read(
        HKEY_LOCAL_MACHINE,
        (ACTIVE_SETUP, "Executable"),
        RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
    )? {
        Some(bytes) => {
            let units: Vec<_> = bytes
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .take_while(|&unit| unit != 0)
                .collect();
            PathBuf::from(OsString::from_wide(&units))
        }
        None => std::env::current_exe()?,
    };
    if !executable.is_absolute() || !executable.try_exists()? {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "The installed executable is unavailable",
        ));
    }
    run_command(&executable)
}

fn run_command(executable: &Path) -> io::Result<Vec<u8>> {
    let mut command = OsString::from("\"");
    command.push(executable);
    command.push("\" --silent");
    let command = wide(&command);
    // Run commands are limited to 260 UTF-16 code units, excluding the terminator.
    if command.len() > 261 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Startup command exceeds the Windows Run limit",
        ));
    }
    Ok(command.into_iter().flat_map(u16::to_le_bytes).collect())
}

// Only reads can target a machine hive. All mutations are per-user.
trait Registry {
    fn read(&self, hive: isize, entry: Entry, flags: u32) -> io::Result<Option<Vec<u8>>>;
    fn write(&mut self, entry: Entry, value_type: u32, bytes: &[u8]) -> io::Result<()>;
    fn delete(&mut self, entry: Entry) -> io::Result<bool>;
}

struct Windows;

impl Registry for Windows {
    fn read(&self, hive: isize, (key, name): Entry, flags: u32) -> io::Result<Option<Vec<u8>>> {
        // The largest valid value we use is a 260-character UTF-16 Run command.
        let mut bytes = [0u8; 522];
        let mut length = bytes.len() as u32;
        let result = unsafe {
            RegGetValueW(
                hive,
                wide(key.as_ref()).as_ptr(),
                wide(name.as_ref()).as_ptr(),
                flags,
                ptr::null_mut(),
                bytes.as_mut_ptr(),
                &mut length,
            )
        };
        match result {
            0 => Ok(Some(bytes[..length as usize].to_vec())),
            2 | 3 => Ok(None), // ERROR_FILE_NOT_FOUND or ERROR_PATH_NOT_FOUND.
            result => Err(io::Error::from_raw_os_error(result)),
        }
    }

    fn write(&mut self, (key, name): Entry, value_type: u32, bytes: &[u8]) -> io::Result<()> {
        let result = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                wide(key.as_ref()).as_ptr(),
                wide(name.as_ref()).as_ptr(),
                value_type,
                bytes.as_ptr(),
                bytes.len() as u32,
            )
        };
        match result {
            0 => Ok(()),
            result => Err(io::Error::from_raw_os_error(result)),
        }
    }

    fn delete(&mut self, (key, name): Entry) -> io::Result<bool> {
        let result = unsafe {
            RegDeleteKeyValueW(
                HKEY_CURRENT_USER,
                wide(key.as_ref()).as_ptr(),
                wide(name.as_ref()).as_ptr(),
            )
        };
        deletion_result(result)
    }
}

fn clear_active_setup() -> io::Result<()> {
    let result = unsafe {
        RegDeleteKeyExW(
            HKEY_CURRENT_USER,
            wide(ACTIVE_SETUP.as_ref()).as_ptr(),
            KEY_WOW64_64KEY,
            0,
        )
    };
    deletion_result(result).map(|_| ())
}

fn deletion_result(result: i32) -> io::Result<bool> {
    match result {
        0 => Ok(true),
        2 | 3 => Ok(false),
        result => Err(io::Error::from_raw_os_error(result)),
    }
}

const HKEY_CURRENT_USER: isize = 0x8000_0001_u32 as i32 as isize;
const HKEY_LOCAL_MACHINE: isize = 0x8000_0002_u32 as i32 as isize;
const REG_SZ: u32 = 1;
const REG_BINARY: u32 = 3;
const REG_DWORD: u32 = 4;
const RRF_RT_REG_SZ: u32 = 2;
const RRF_RT_REG_BINARY: u32 = 8;
const RRF_RT_REG_DWORD: u32 = 0x10;
const RRF_SUBKEY_WOW6464KEY: u32 = 0x10000;
const RRF_SUBKEY_WOW6432KEY: u32 = 0x20000;
const KEY_WOW64_64KEY: u32 = 0x100;

#[link(name = "advapi32")]
extern "system" {
    fn RegGetValueW(
        key: isize,
        subkey: *const u16,
        name: *const u16,
        flags: u32,
        value_type: *mut u32,
        bytes: *mut u8,
        length: *mut u32,
    ) -> i32;
    fn RegSetKeyValueW(
        key: isize,
        subkey: *const u16,
        name: *const u16,
        value_type: u32,
        bytes: *const u8,
        length: u32,
    ) -> i32;
    fn RegDeleteKeyValueW(key: isize, subkey: *const u16, name: *const u16) -> i32;
    fn RegDeleteKeyExW(key: isize, subkey: *const u16, view: u32, reserved: u32) -> i32;
}

#[link(name = "shell32")]
extern "system" {
    fn SHGetFolderPathW(
        window: isize,
        folder: i32,
        token: isize,
        flags: u32,
        path: *mut u16,
    ) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[derive(Default)]
    struct TestRegistry {
        user: HashMap<Entry, (u32, Vec<u8>)>,
        machine: HashMap<(Entry, u32), Vec<u8>>,
    }

    impl Registry for TestRegistry {
        fn read(&self, hive: isize, entry: Entry, flags: u32) -> io::Result<Option<Vec<u8>>> {
            if hive == HKEY_LOCAL_MACHINE {
                return Ok(self.machine.get(&(entry, flags)).cloned());
            }
            assert_eq!(hive, HKEY_CURRENT_USER);
            Ok(self.user.get(&entry).map(|(kind, bytes)| {
                assert_eq!(flags, 1 << kind);
                bytes.clone()
            }))
        }

        fn write(&mut self, entry: Entry, kind: u32, bytes: &[u8]) -> io::Result<()> {
            self.user.insert(entry, (kind, bytes.to_vec()));
            Ok(())
        }

        fn delete(&mut self, entry: Entry) -> io::Result<bool> {
            Ok(self.user.remove(&entry).is_some())
        }
    }

    #[test]
    fn quotes_the_installed_executable_and_preserves_non_ascii() {
        let executable = Path::new(r"C:\Program Files\AI配置管理器\ai-config-manager.exe");
        let expected = wide(OsStr::new(
            r#""C:\Program Files\AI配置管理器\ai-config-manager.exe" --silent"#,
        ));
        let actual = run_command(executable).unwrap();
        assert_eq!(
            actual,
            expected
                .into_iter()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn first_login_persists_the_default_and_only_installer_removal_allows_restore() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let executable = directory.path().join("AI 配置管理器.exe");
        std::fs::write(&executable, []).unwrap();
        let mut registry = TestRegistry::default();
        registry.machine.insert(
            (
                (ACTIVE_SETUP, "Executable"),
                RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
            ),
            wide(executable.as_os_str())
                .into_iter()
                .flat_map(u16::to_le_bytes)
                .collect(),
        );
        reconcile_registration(&mut registry, &mut SettingsState::load(path.clone())).unwrap();
        let mut preferences = SettingsState::load(path);
        assert!(preferences.settings.autostart_default_applied);
        let expected = run_command(&executable).unwrap();
        assert_eq!(registry.user[&RUN].1, expected);

        let previous = Path::new(r"C:\Old\ai-config-manager.exe");
        remove_installed_run(&mut registry, previous).unwrap();
        assert_eq!(registry.user[&RUN].1, expected);
        assert!(!registry.user.contains_key(&REMOVED_RUN));
        remove_installed_run(&mut registry, &executable).unwrap();
        assert!(!registry.user.contains_key(&RUN));
        assert_eq!(registry.user[&REMOVED_RUN], (REG_DWORD, vec![1, 0, 0, 0]));
        reconcile_registration(&mut registry, &mut preferences).unwrap();
        assert_eq!(registry.user[&RUN].1, expected);
        assert!(!registry.user.contains_key(&REMOVED_RUN));

        registry.delete(RUN).unwrap();
        reconcile_registration(&mut registry, &mut preferences).unwrap();
        assert!(!registry.user.contains_key(&RUN));
        registry
            .write(RUN, REG_SZ, &run_command(previous).unwrap())
            .unwrap();
        reconcile_registration(&mut registry, &mut preferences).unwrap();
        assert_eq!(registry.user[&RUN].1, expected);
    }

    #[test]
    fn machine_opt_out_in_either_view_survives_migration_until_the_user_enables_startup() {
        for view in [RRF_SUBKEY_WOW6464KEY, RRF_SUBKEY_WOW6432KEY] {
            for entry in [APPROVAL, APPROVAL32] {
                let directory = tempfile::tempdir().unwrap();
                let mut preferences = SettingsState::load(directory.path().join("settings.json"));
                let mut registry = TestRegistry::default();
                let mut disabled = ENABLED;
                disabled[0] = 7;
                registry.machine.insert(
                    (APPROVAL, RRF_RT_REG_BINARY | RRF_SUBKEY_WOW6464KEY),
                    ENABLED.to_vec(),
                );
                registry
                    .machine
                    .insert((entry, RRF_RT_REG_BINARY | view), disabled.to_vec());
                reconcile_registration(&mut registry, &mut preferences).unwrap();
                assert!(!registry.user.contains_key(&RUN));
                assert_eq!(registry.user[&APPROVAL].1, disabled);

                registry
                    .write(REMOVED_RUN, REG_DWORD, &1u32.to_le_bytes())
                    .unwrap();
                set_registration(&mut registry, true).unwrap();
                assert!(!registry.user.contains_key(&REMOVED_RUN));
                reconcile_registration(&mut registry, &mut preferences).unwrap();
                assert!(Registration::read(&registry).unwrap().enabled());
                assert_eq!(
                    registry.machine[&(entry, RRF_RT_REG_BINARY | view)],
                    disabled
                );
            }
        }
    }

    #[test]
    fn explicit_disable_and_windows_opt_out_both_prevent_reinstallation() {
        let directory = tempfile::tempdir().unwrap();
        let mut preferences = SettingsState::load(directory.path().join("settings.json"));
        let mut registry = TestRegistry::default();
        reconcile_registration(&mut registry, &mut preferences).unwrap();
        registry
            .write(REMOVED_RUN, REG_DWORD, &1u32.to_le_bytes())
            .unwrap();
        set_registration(&mut registry, false).unwrap();
        assert!(!registry.user.contains_key(&REMOVED_RUN));
        assert!(!registry.user.contains_key(&RUN));
        let disabled = registry.user[&APPROVAL].clone();
        assert!(!approval_allows(&disabled.1).unwrap());

        registry
            .write(REMOVED_RUN, REG_DWORD, &1u32.to_le_bytes())
            .unwrap();
        reconcile_registration(&mut registry, &mut preferences).unwrap();
        assert!(!registry.user.contains_key(&RUN));
        assert!(!registry.user.contains_key(&REMOVED_RUN));
        assert_eq!(registry.user[&APPROVAL], disabled);
    }

    #[test]
    fn unreadable_legacy_approval_preserves_the_pending_restore_for_retry() {
        let directory = tempfile::tempdir().unwrap();
        let mut preferences = SettingsState::load(directory.path().join("settings.json"));
        let mut registry = TestRegistry::default();
        registry
            .write(REMOVED_RUN, REG_DWORD, &1u32.to_le_bytes())
            .unwrap();
        registry.machine.insert(
            (APPROVAL32, RRF_RT_REG_BINARY | RRF_SUBKEY_WOW6432KEY),
            vec![3],
        );
        assert!(reconcile_registration(&mut registry, &mut preferences).is_err());
        assert!(!preferences.settings.autostart_default_applied);
        assert!(registry.user.contains_key(&REMOVED_RUN));
        assert!(!registry.user.contains_key(&RUN));
    }

    #[test]
    fn startup_approved_blocks_or_reports_an_unrecognized_record() {
        let mut approval = ENABLED;
        for enabled in [2, 6] {
            approval[0] = enabled;
            assert!(approval_allows(&approval).unwrap());
        }
        for disabled in [3, 7] {
            approval[0] = disabled;
            assert!(!approval_allows(&approval).unwrap());
        }
        assert!(approval_allows(&approval[..4]).is_err());
    }
}
