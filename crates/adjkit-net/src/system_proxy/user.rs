use std::fmt;
use std::io;

use super::{ProxySetting, ProxySettings, SettingValue, SystemProxyError};

/// The proxy settings of the current Windows user, as shown in the Windows settings.
///
/// Browsers and most other programs follow them.
pub struct UserProxySettings {
    announce: Box<dyn Fn() + Send + Sync>,
}

impl UserProxySettings {
    /// Opens the settings. Returns [`SystemProxyError::Unsupported`] on other systems.
    ///
    /// `announce` has to tell running programs that the settings changed. Without that, some of
    /// them use the old settings until they are restarted. On Windows, call
    /// `InternetSetOptionW` from `wininet.dll` without a handle and buffer, first with
    /// `INTERNET_OPTION_SETTINGS_CHANGED` (39) and then with `INTERNET_OPTION_REFRESH` (37).
    /// This crate cannot do it, because it contains no unsafe code.
    pub fn open(announce: impl Fn() + Send + Sync + 'static) -> Result<Self, SystemProxyError> {
        if cfg!(windows) {
            Ok(Self {
                announce: Box::new(announce),
            })
        } else {
            Err(SystemProxyError::Unsupported)
        }
    }
}

impl ProxySettings for UserProxySettings {
    fn read(&self, setting: ProxySetting) -> io::Result<Option<SettingValue>> {
        registry::read(setting)
    }

    fn write(&self, setting: ProxySetting, value: Option<&SettingValue>) -> io::Result<()> {
        registry::write(setting, value)
    }

    fn announce(&self) {
        (self.announce)();
    }
}

impl fmt::Debug for UserProxySettings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("UserProxySettings")
    }
}

#[cfg(windows)]
mod registry {
    use std::io;

    use windows_registry::{CURRENT_USER, Result};

    use super::{ProxySetting, SettingValue};

    const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";
    /// `ERROR_FILE_NOT_FOUND` in the form that this library uses.
    const NOT_FOUND: u32 = 0x8007_0002;

    pub(super) fn read(setting: ProxySetting) -> io::Result<Option<SettingValue>> {
        let key = CURRENT_USER.open(KEY)?;
        let name = name(setting);
        // Text in place of a number, or the reverse, is an error, because it could not be restored.
        none_if_missing(match setting {
            ProxySetting::ProxyEnable | ProxySetting::AutoDetect => {
                key.get_u32(name).map(SettingValue::Number)
            }
            ProxySetting::ProxyServer | ProxySetting::AutoConfigUrl => {
                key.get_string(name).map(SettingValue::Text)
            }
        })
    }

    pub(super) fn write(setting: ProxySetting, value: Option<&SettingValue>) -> io::Result<()> {
        let key = CURRENT_USER.options().read().write().open(KEY)?;
        let name = name(setting);
        match value {
            Some(SettingValue::Number(number)) => key.set_u32(name, *number)?,
            Some(SettingValue::Text(text)) => key.set_string(name, text)?,
            None => {
                none_if_missing(key.remove_value(name))?;
            }
        }
        Ok(())
    }

    fn none_if_missing<T>(result: Result<T>) -> io::Result<Option<T>> {
        match result {
            Ok(value) => Ok(Some(value)),
            // Not `io::Error::kind`, which only some versions of the library fill in.
            Err(error) if error.code().0.cast_unsigned() == NOT_FOUND => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    const fn name(setting: ProxySetting) -> &'static str {
        match setting {
            ProxySetting::ProxyEnable => "ProxyEnable",
            ProxySetting::ProxyServer => "ProxyServer",
            ProxySetting::AutoConfigUrl => "AutoConfigURL",
            ProxySetting::AutoDetect => "AutoDetect",
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn only_a_missing_value_is_no_error() {
            let system_error = |code| Err::<(), _>(io::Error::from_raw_os_error(code).into());
            assert_eq!(none_if_missing(Ok(1)).unwrap(), Some(1));
            assert_eq!(none_if_missing(system_error(2)).unwrap(), None);
            none_if_missing(system_error(5)).unwrap_err();
        }
    }
}

#[cfg(not(windows))]
mod registry {
    use std::io;

    use super::{ProxySetting, SettingValue};

    pub(super) fn read(_: ProxySetting) -> io::Result<Option<SettingValue>> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) fn write(_: ProxySetting, _: Option<&SettingValue>) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}
