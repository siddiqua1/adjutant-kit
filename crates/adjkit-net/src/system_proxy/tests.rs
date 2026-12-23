use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use tempfile::TempDir;

use super::ProxySetting::{AutoConfigUrl, AutoDetect, ProxyEnable, ProxyServer};
use super::*;

type Values = BTreeMap<ProxySetting, SettingValue>;

#[derive(Default)]
struct Fake {
    values: Values,
    /// Writing this setting fails.
    broken: Option<ProxySetting>,
    announcements: usize,
    /// Every write checks that this file was there first.
    state_file: PathBuf,
}

/// Settings in memory. Clones share them, like programs share the real ones.
#[derive(Clone, Default)]
struct FakeSettings(Arc<Mutex<Fake>>);

impl FakeSettings {
    fn new(values: Values, state_file: &Path) -> Self {
        Self(Arc::new(Mutex::new(Fake {
            values,
            state_file: state_file.to_owned(),
            ..Fake::default()
        })))
    }

    fn lock(&self) -> MutexGuard<'_, Fake> {
        self.0.lock().unwrap()
    }

    fn values(&self) -> Values {
        self.lock().values.clone()
    }
}

impl ProxySettings for FakeSettings {
    fn read(&self, setting: ProxySetting) -> io::Result<Option<SettingValue>> {
        Ok(self.lock().values.get(&setting).cloned())
    }

    fn write(&self, setting: ProxySetting, value: Option<&SettingValue>) -> io::Result<()> {
        let mut fake = self.lock();
        assert!(fake.state_file.exists(), "changed before it was saved");
        if fake.broken == Some(setting) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        match value {
            Some(value) => fake.values.insert(setting, value.clone()),
            None => fake.values.remove(&setting),
        };
        Ok(())
    }

    fn announce(&self) {
        self.lock().announcements += 1;
    }
}

fn text(value: &str) -> SettingValue {
    SettingValue::Text(value.to_owned())
}

fn number(value: u32) -> SettingValue {
    SettingValue::Number(value)
}

/// A user with a fixed company proxy and automatic detection.
fn company_settings() -> Values {
    Values::from([
        (ProxyEnable, number(1)),
        (ProxyServer, text("proxy.example.test:3128")),
        (AutoDetect, number(1)),
    ])
}

fn pac(port: u16) -> SystemProxyTarget {
    SystemProxyTarget::Pac {
        url: format!("http://127.0.0.1:{port}/proxy.pac"),
    }
}

fn all_traffic() -> SystemProxyTarget {
    SystemProxyTarget::AllTraffic {
        proxy: SocketAddr::from(([127, 0, 0, 1], 8080)),
    }
}

fn setup(values: Values) -> (TempDir, PathBuf, FakeSettings) {
    let dir = TempDir::new().unwrap();
    let state_file = dir.path().join("proxy").join("state.json");
    let settings = FakeSettings::new(values, &state_file);
    (dir, state_file, settings)
}

#[test]
fn a_pac_script_replaces_the_settings_until_the_guard_is_dropped() {
    let (_dir, state_file, settings) = setup(company_settings());

    let guard = SystemProxyGuard::enable(settings.clone(), &state_file, &pac(8080)).unwrap();
    assert_eq!(
        settings.values(),
        Values::from([
            (ProxyEnable, number(0)),
            (ProxyServer, text("proxy.example.test:3128")),
            (AutoConfigUrl, text("http://127.0.0.1:8080/proxy.pac")),
            (AutoDetect, number(0)),
        ])
    );
    let announced = settings.lock().announcements;
    assert!(announced > 0);

    drop(guard);
    assert_eq!(settings.values(), company_settings());
    assert!(settings.lock().announcements > announced);
    assert!(!state_file.exists());
}

#[test]
fn debug_output_shows_no_old_values() {
    let old_script = text("http://example.test/company.pac?token=secret");
    let (_dir, state_file, settings) = setup(Values::from([(AutoConfigUrl, old_script)]));
    let guard = SystemProxyGuard::enable(settings, &state_file, &pac(8080)).unwrap();
    let shown = format!("{guard:?}");
    assert!(shown.contains("AutoConfigUrl"), "{shown}");
    assert!(!shown.contains("secret"), "{shown}");
}

#[test]
fn a_fixed_proxy_also_removes_a_script_that_would_win() {
    let mut before = company_settings();
    before.insert(AutoConfigUrl, text("http://example.test/company.pac"));
    let (_dir, state_file, settings) = setup(before.clone());

    let guard = SystemProxyGuard::enable(settings.clone(), &state_file, &all_traffic()).unwrap();
    assert_eq!(
        settings.values(),
        Values::from([
            (ProxyEnable, number(1)),
            (ProxyServer, text("127.0.0.1:8080")),
            (AutoDetect, number(0)),
        ])
    );

    guard.restore().unwrap();
    assert_eq!(settings.values(), before);
}

#[test]
fn a_crash_does_not_lose_the_original_settings() {
    let (_dir, state_file, settings) = setup(company_settings());
    let crashed = SystemProxyGuard::enable(settings.clone(), &state_file, &pac(8080)).unwrap();
    std::mem::forget(crashed);

    let next = SystemProxyGuard::enable(settings.clone(), &state_file, &pac(9090)).unwrap();
    assert_eq!(
        settings.values()[&AutoConfigUrl],
        text("http://127.0.0.1:9090/proxy.pac")
    );
    std::mem::forget(next);

    assert_eq!(
        SystemProxyGuard::recover(&settings, &state_file).unwrap(),
        Recovery::Restored
    );
    assert_eq!(settings.values(), company_settings());
    assert_eq!(
        SystemProxyGuard::recover(&settings, &state_file).unwrap(),
        Recovery::NotNeeded
    );
}

#[test]
fn changes_by_others_are_kept() {
    let (_dir, state_file, settings) = setup(company_settings());
    let guard = SystemProxyGuard::enable(settings.clone(), &state_file, &pac(8080)).unwrap();
    let theirs = text("http://example.test/new.pac");
    settings.lock().values.insert(AutoConfigUrl, theirs.clone());

    drop(guard);
    let mut expected = company_settings();
    expected.insert(AutoConfigUrl, theirs);
    assert_eq!(settings.values(), expected);
}

#[test]
fn a_failed_change_undoes_the_ones_before_it() {
    let (_dir, state_file, settings) = setup(company_settings());
    settings.lock().broken = Some(AutoDetect);

    let error = SystemProxyGuard::enable(settings.clone(), &state_file, &pac(8080)).unwrap_err();
    assert!(matches!(error, SystemProxyError::Settings(_)));
    assert_eq!(settings.values(), company_settings());
    assert!(!state_file.exists());
}

#[test]
fn a_failed_restore_can_be_repeated_at_the_next_start() {
    let (_dir, state_file, settings) = setup(company_settings());
    let guard = SystemProxyGuard::enable(settings.clone(), &state_file, &pac(8080)).unwrap();

    settings.lock().broken = Some(ProxyEnable);
    assert!(guard.restore().is_err());
    // One failure must not keep the other values from being restored.
    let mut all_but_one = company_settings();
    all_but_one.insert(ProxyEnable, number(0));
    assert_eq!(settings.values(), all_but_one);

    settings.lock().broken = None;
    assert_eq!(
        SystemProxyGuard::recover(&settings, &state_file).unwrap(),
        Recovery::Restored
    );
    assert_eq!(settings.values(), company_settings());
}

#[test]
fn a_damaged_state_file_does_not_block_later_starts() {
    let (_dir, state_file, settings) = setup(company_settings());
    fs::create_dir_all(state_file.parent().unwrap()).unwrap();
    fs::write(&state_file, "{\"changes\": [").unwrap();

    assert_eq!(
        SystemProxyGuard::recover(&settings, &state_file).unwrap(),
        Recovery::StateDamaged
    );
    assert_eq!(settings.values(), company_settings());
    assert!(state_file.with_extension("json.damaged").exists());
    drop(SystemProxyGuard::enable(settings.clone(), &state_file, &pac(8080)).unwrap());
    assert_eq!(settings.values(), company_settings());
}

#[test]
fn a_leftover_that_names_our_own_proxy_is_not_restored() {
    for target in [pac(8080), all_traffic()] {
        let (_dir, state_file, settings) = setup(Values::new());
        std::mem::forget(SystemProxyGuard::enable(settings.clone(), &state_file, &target).unwrap());
        fs::remove_file(&state_file).unwrap();

        drop(SystemProxyGuard::enable(settings.clone(), &state_file, &target).unwrap());
        let after = settings.values();
        assert_eq!(after.get(&AutoConfigUrl), None);
        assert_eq!(after.get(&ProxyServer), None);
        assert_eq!(after.get(&ProxyEnable), Some(&number(0)));
    }
}

#[cfg(all(feature = "system-proxy", not(windows)))]
#[test]
fn other_systems_are_unsupported() {
    assert!(matches!(
        UserProxySettings::open(|| ()),
        Err(SystemProxyError::Unsupported)
    ));
}
