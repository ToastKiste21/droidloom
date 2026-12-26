//! The few sentences Droidloom shows on the desktop, in the user's language.
//!
//! They speak of Android: that is what the user knows. Terminal output and
//! logs stay English.
use std::{env, ffi::OsString};

/// A language the sentences exist in.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Language {
    /// Also for every language without its own.
    English,
    /// `de`, in any country.
    German,
}

impl Language {
    /// The session's language, as gettext finds it for messages.
    #[must_use]
    pub fn current() -> Self {
        Self::of(|name| env::var_os(name))
    }

    /// The first of these that is set and not empty decides.
    fn of(variable: impl Fn(&str) -> Option<OsString>) -> Self {
        let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
            .into_iter()
            .filter_map(variable)
            .find(|value| !value.is_empty())
            .unwrap_or_default();
        let locale = locale.to_string_lossy();
        // de, de_DE.UTF-8, de_AT@euro; C and POSIX are English.
        let language = locale.split(['_', '.', '@']).next().unwrap_or_default();
        if language.eq_ignore_ascii_case("de") {
            Self::German
        } else {
            Self::English
        }
    }

    fn pick(self, english: &'static str, german: &'static str) -> &'static str {
        match self {
            Self::English => english,
            Self::German => german,
        }
    }

    /// Android starts: summary and body.
    #[must_use]
    pub fn starting(self) -> (&'static str, &'static str) {
        (
            self.pick("Android is starting", "Android startet"),
            self.pick(
                "Android apps open once it is ready.",
                "Android-Apps öffnen sich, sobald es bereit ist.",
            ),
        )
    }

    /// Android did not start.
    #[must_use]
    pub fn start_failed(self) -> &'static str {
        self.pick(
            "Android could not start",
            "Android konnte nicht gestartet werden",
        )
    }

    /// An app the user tapped does not open.
    #[must_use]
    pub fn launch_failed(self) -> &'static str {
        self.pick("Could not open the app", "App konnte nicht geöffnet werden")
    }

    /// An APK is being installed: summary and body.
    #[must_use]
    pub fn installing(self, file: &str) -> (String, &'static str) {
        (
            match self {
                Self::English => format!("Installing {file}"),
                Self::German => format!("{file} wird installiert"),
            },
            self.pick(
                "Android starts first if it is not running.",
                "Läuft Android noch nicht, startet es zuerst.",
            ),
        )
    }

    /// An APK was installed.
    #[must_use]
    pub fn installed(self, file: &str) -> String {
        match self {
            Self::English => format!("Installed {file}"),
            Self::German => format!("{file} ist installiert"),
        }
    }

    /// An APK was not installed.
    #[must_use]
    pub fn install_failed(self, file: &str) -> String {
        match self {
            Self::English => format!("Could not install {file}"),
            Self::German => format!("{file} konnte nicht installiert werden"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn language(variables: &[(&str, &str)]) -> Language {
        Language::of(|name| {
            variables
                .iter()
                .find(|(variable, _)| *variable == name)
                .map(|(_, value)| value.into())
        })
    }

    #[test]
    fn the_first_variable_set_decides() {
        use Language::{English, German};
        for (variables, expected) in [
            (&[][..], English),
            (&[("LANG", "")], English),
            (&[("LANG", "C")], English),
            (&[("LANG", "den_CA")], English),
            (&[("LANG", "de")], German),
            (&[("LANG", "de_DE.UTF-8")], German),
            (&[("LANG", "de_AT@euro")], German),
            (&[("LC_ALL", ""), ("LANG", "de_DE.UTF-8")], German),
            (
                &[("LC_MESSAGES", "C.UTF-8"), ("LANG", "de_DE.UTF-8")],
                English,
            ),
            (
                &[("LC_ALL", "de_DE.UTF-8"), ("LC_MESSAGES", "en_US.UTF-8")],
                German,
            ),
        ] {
            assert_eq!(language(variables), expected, "{variables:?}");
        }
    }
}
