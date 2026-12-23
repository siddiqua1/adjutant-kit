use std::collections::{BTreeMap, BTreeSet};
use std::net::TcpListener;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tempfile::TempDir;

use super::ProxySetting::{AutoConfigUrl, AutoDetect, ProxyEnable, ProxyServer};
use super::*;

type Values = BTreeMap<ProxySetting, SettingValue>;

#[derive(Default)]
struct Fake {
    values: Values,
    /// Writing this setting fails.
    broken: Option<ProxySetting>,
    /// After so many changes all others fail, as if the application had crashed.
    changes_left: Option<usize>,
    announcements: usize,
    /// Every write checks that something was saved here first.
    state_dir: PathBuf,
    /// Where programs on this computer listen.
    running: BTreeSet<SocketAddr>,
}

/// Settings in memory. Clones share them, like programs share the real ones.
#[derive(Clone, Default)]
struct FakeSettings(Arc<Mutex<Fake>>);

impl FakeSettings {
    fn lock(&self) -> MutexGuard<'_, Fake> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn values(&self) -> Values {
        self.lock().values.clone()
    }

    fn leads_to(&self) -> Option<SettingValue> {
        destination(&self.values())
    }
}

/// Returns what gets the traffic. A script wins over a fixed proxy.
fn destination(values: &Values) -> Option<SettingValue> {
    let fixed = || {
        let is_on = values.get(&ProxyEnable) == Some(&number(1));
        values.get(&ProxyServer).filter(|_| is_on)
    };
    values.get(&AutoConfigUrl).or_else(fixed).cloned()
}

impl ProxySettings for FakeSettings {
    fn read(&self, setting: ProxySetting) -> io::Result<Option<SettingValue>> {
        Ok(self.lock().values.get(&setting).cloned())
    }

    fn write(&self, setting: ProxySetting, value: Option<&SettingValue>) -> io::Result<()> {
        let mut fake = self.lock();
        let saved = fs::read_dir(&fake.state_dir).is_ok_and(|files| files.count() > 0);
        assert!(saved, "changed before it was saved");
        if fake.broken == Some(setting) || fake.changes_left == Some(0) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        fake.changes_left = fake.changes_left.map(|left| left - 1);
        match value {
            Some(value) => fake.values.insert(setting, value.clone()),
            None => fake.values.remove(&setting),
        };
        Ok(())
    }

    fn announce(&self) {
        self.lock().announcements += 1;
    }

    fn answers(&self, address: SocketAddr) -> bool {
        assert!(address.ip().is_loopback(), "asked another computer");
        self.lock().running.contains(&address)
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

fn fixed_proxy(address: &str) -> Values {
    Values::from([(ProxyEnable, number(1)), (ProxyServer, text(address))])
}

fn script(url: &str) -> Values {
    Values::from([(AutoConfigUrl, text(url))])
}

fn local(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn pac(port: u16) -> SystemProxyTarget {
    SystemProxyTarget::Pac {
        url: format!("http://127.0.0.1:{port}/proxy.pac"),
    }
}

fn all_traffic(port: u16) -> SystemProxyTarget {
    SystemProxyTarget::AllTraffic { proxy: local(port) }
}

fn setup(values: Values) -> (TempDir, PathBuf, FakeSettings) {
    let dir = TempDir::new().unwrap();
    let state_file = dir.path().join("proxy").join("state.json");
    let settings = FakeSettings::default();
    settings.lock().values = values;
    settings.lock().state_dir = state_file.parent().unwrap().to_owned();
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

    let guard =
        SystemProxyGuard::enable(settings.clone(), &state_file, &all_traffic(8080)).unwrap();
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
    for target in [pac(8080), all_traffic(8080)] {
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

#[test]
fn a_program_that_ended_does_not_get_the_traffic_back() {
    for target in [pac(8080), all_traffic(8080)] {
        for before in [
            fixed_proxy("127.0.0.1:8888"),
            fixed_proxy("http=127.0.0.1:8888;https=127.0.0.1:8888"),
            script("http://localhost:8888/proxy.pac"),
        ] {
            let (_dir, state_file, settings) = setup(before.clone());
            settings.lock().running.insert(local(8888));
            let enable = || SystemProxyGuard::enable(settings.clone(), &state_file, &target);

            // It still runs.
            assert_eq!(enable().unwrap().restore().unwrap(), Recovery::Restored);
            assert_eq!(settings.values(), before);

            // It ended and switched its proxy off.
            let guard = enable().unwrap();
            settings.lock().running.clear();
            settings.lock().values.insert(ProxyEnable, number(0));
            guard.restore().unwrap();
            assert_eq!(settings.leads_to(), None, "{target:?} {before:?}");

            // It crashed.
            settings.lock().values = before.clone();
            settings.lock().running.insert(local(8888));
            let guard = enable().unwrap();
            settings.lock().running.clear();
            assert_eq!(guard.restore().unwrap(), Recovery::LeftOff);
            assert_eq!(settings.leads_to(), None, "{target:?} {before:?}");

            // This application crashed as well.
            settings.lock().values = before;
            settings.lock().running.insert(local(8888));
            std::mem::forget(enable().unwrap());
            settings.lock().running.clear();
            let recovery = SystemProxyGuard::recover(&settings, &state_file).unwrap();
            assert_eq!(recovery, Recovery::LeftOff);
            assert_eq!(settings.leads_to(), None);
        }
    }
}

#[test]
fn a_program_that_did_not_run_is_not_remembered() {
    for target in [pac(8080), all_traffic(8080)] {
        for before in [
            fixed_proxy("127.0.0.1:8888"),
            script("http://127.0.0.1:8888/proxy.pac"),
        ] {
            let (_dir, state_file, settings) = setup(before);
            let guard = SystemProxyGuard::enable(settings.clone(), &state_file, &target).unwrap();
            // Whatever listens there now is something else.
            settings.lock().running.insert(local(8888));
            guard.restore().unwrap();
            assert_eq!(settings.leads_to(), None);
        }
    }
}

/// Upper case letters are starts, lower case letters are ends.
#[test]
fn two_applications_start_and_end_in_any_order() {
    let kinds = [pac, all_traffic];
    for before in [
        Values::new(),
        company_settings(),
        script("http://example.test/company.pac"),
        fixed_proxy("127.0.0.1:8888"),
        script("http://127.0.0.1:8888/proxy.pac"),
    ] {
        for (first, second) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
            for order in ["AaBb", "ABba", "ABab"] {
                let targets =
                    BTreeMap::from([('a', kinds[first](1111)), ('b', kinds[second](2222))]);
                let ports = BTreeMap::from([('a', local(1111)), ('b', local(2222))]);
                let (_dir, state_file, settings) = setup(before.clone());
                settings.lock().running.insert(local(8888));
                let mut guards = BTreeMap::new();
                for step in order.chars() {
                    let app = step.to_ascii_lowercase();
                    let context = format!("{order} {step} {first}{second} {before:?}");
                    if step.is_ascii_uppercase() {
                        settings.lock().running.insert(ports[&app]);
                        let state_file = state_file.with_file_name(format!("{app}.json"));
                        let target = &targets[&app];
                        let guard = SystemProxyGuard::enable(settings.clone(), state_file, target);
                        guards.insert(app, guard.unwrap());
                        assert!(guards[&app].is_active().unwrap(), "{context}");
                        continue;
                    }
                    guards.remove(&app).unwrap().restore().unwrap();
                    settings.lock().running.remove(&ports[&app]);

                    // Nothing leads to a program that has ended.
                    let now = settings.leads_to();
                    let is_gone = |app: char| match &targets[&app] {
                        SystemProxyTarget::Pac { url } => now == Some(text(url)),
                        SystemProxyTarget::AllTraffic { proxy } => {
                            now == Some(text(&proxy.to_string()))
                        }
                    };
                    assert!(!is_gone(app), "{context}");
                    if guards.is_empty() && order == "ABab" {
                        // The second one only knows what the first one had set. So the settings
                        // from before can be lost, but then there is no proxy at all.
                        let is_back = now == destination(&before);
                        assert!(is_back || now.is_none(), "{context}");
                    } else if guards.is_empty() {
                        assert_eq!(settings.values(), before, "{context}");
                    } else if app == 'a' {
                        // The other one is not cut off, unless the script of the person is back.
                        let script = before.get(&AutoConfigUrl);
                        assert!(is_gone('b') || now.as_ref() == script, "{context}");
                    }
                }
            }
        }
    }
}

#[test]
fn a_crash_after_any_change_is_repaired_at_the_next_start() {
    for before in [
        Values::new(),
        company_settings(),
        script("http://example.test/company.pac"),
        fixed_proxy("127.0.0.1:8888"),
    ] {
        for target in [pac(8080), all_traffic(8080)] {
            for changes in 0..=4 {
                let (_dir, state_file, settings) = setup(before.clone());
                settings.lock().running.insert(local(8888));
                let enable = || SystemProxyGuard::enable(settings.clone(), &state_file, &target);
                let recover = || {
                    settings.lock().changes_left = None;
                    SystemProxyGuard::recover(&settings, &state_file).unwrap();
                    assert_eq!(settings.values(), before, "{changes} {target:?}");
                };

                settings.lock().changes_left = Some(changes);
                if let Ok(guard) = enable() {
                    std::mem::forget(guard);
                }
                recover();

                let guard = enable().unwrap();
                settings.lock().changes_left = Some(changes);
                let _ = guard.restore();
                recover();
            }
        }
    }
}

#[test]
fn an_application_can_find_out_that_it_gets_no_traffic_any_more() {
    let other_script = (AutoConfigUrl, text("http://example.test/new.pac"));
    let cases = [
        (pac(8080), other_script.clone(), false),
        (pac(8080), (AutoDetect, number(1)), false),
        // The script wins over this one.
        (pac(8080), (ProxyEnable, number(1)), true),
        (all_traffic(8080), other_script, false),
        (all_traffic(8080), (AutoDetect, number(1)), false),
        (all_traffic(8080), (ProxyEnable, number(0)), false),
        (all_traffic(8080), (ProxyServer, text("127.0.0.1:1")), false),
    ];
    for (target, (setting, value), expected) in cases {
        let (_dir, state_file, settings) = setup(company_settings());
        let guard = SystemProxyGuard::enable(settings.clone(), &state_file, &target).unwrap();
        assert!(guard.is_active().unwrap());
        settings.lock().values.insert(setting, value);
        assert_eq!(guard.is_active().unwrap(), expected, "{setting:?}");
    }
}

#[test]
fn state_files_of_older_versions_work() {
    let old = r#"{"changes": [
        {"setting": "auto_config_url", "previous": null, "applied": "http://127.0.0.1:1/x.pac"},
        {"setting": "proxy_enable", "previous": 1, "applied": 0},
        {"setting": "auto_detect", "previous": 1, "applied": 0}
    ]}"#;
    let mut left = company_settings();
    left.insert(AutoConfigUrl, text("http://127.0.0.1:1/x.pac"));
    left.insert(ProxyEnable, number(0));
    left.insert(AutoDetect, number(0));
    let (_dir, state_file, settings) = setup(left);
    fs::create_dir_all(state_file.parent().unwrap()).unwrap();
    fs::write(&state_file, old).unwrap();
    let recovery = SystemProxyGuard::recover(&settings, &state_file).unwrap();
    assert_eq!(recovery, Recovery::Restored);
    assert_eq!(settings.values(), company_settings());
}

#[test]
fn a_program_is_found_by_its_port() {
    /// Uses what the trait provides.
    struct Provided;

    impl ProxySettings for Provided {
        fn read(&self, _: ProxySetting) -> io::Result<Option<SettingValue>> {
            Ok(None)
        }

        fn write(&self, _: ProxySetting, _: Option<&SettingValue>) -> io::Result<()> {
            Ok(())
        }

        fn announce(&self) {}
    }

    let program = TcpListener::bind(local(0)).unwrap();
    let address = program.local_addr().unwrap();
    assert!(Provided.answers(address));
    drop(program);
    assert!(!Provided.answers(address));
}

#[cfg(all(feature = "system-proxy", not(windows)))]
#[test]
fn other_systems_are_unsupported() {
    assert!(matches!(
        UserProxySettings::open(|| ()),
        Err(SystemProxyError::Unsupported)
    ));
}
