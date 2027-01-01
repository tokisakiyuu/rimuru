//! Opens URLs from copy mode on the local desktop.

use std::{
    env,
    ffi::OsString,
    process::{Command, Stdio},
};

use crate::Result;

pub(crate) fn open(url: &str) -> String {
    activate_url(
        url,
        browser_access(cfg!(target_os = "macos"), |key| env::var_os(key)),
        open_url,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BrowserAccess {
    Allowed,
    Disabled,
    Ssh,
    Headless,
}

fn browser_access(macos: bool, get_env: impl Fn(&str) -> Option<OsString>) -> BrowserAccess {
    if let Some(value) = get_env("RIMURU_LENS_OPEN_URL")
        && ["off", "disable", "none"]
            .iter()
            .any(|flag| value.eq_ignore_ascii_case(flag))
    {
        return BrowserAccess::Disabled;
    }
    let nonempty = |key| get_env(key).is_some_and(|value| !value.is_empty());
    if ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .into_iter()
        .any(nonempty)
    {
        BrowserAccess::Ssh
    } else if !macos && !["DISPLAY", "WAYLAND_DISPLAY"].into_iter().any(nonempty) {
        BrowserAccess::Headless
    } else {
        BrowserAccess::Allowed
    }
}

fn is_http_url(url: &str) -> bool {
    url.split_once("://").is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    })
}

fn activate_url(url: &str, access: BrowserAccess, open: impl FnOnce(&str) -> Result<()>) -> String {
    if !is_http_url(url) {
        return "Browser actions support HTTP and HTTPS URLs.".into();
    }
    match access {
        BrowserAccess::Allowed => match open(url) {
            Ok(()) => format!("Opened {url}"),
            Err(error) => format!("Browser open failed: {error} (press Y to copy)."),
        },
        BrowserAccess::Disabled => {
            "Opening URLs is disabled by RIMURU_LENS_OPEN_URL (press Y to copy).".into()
        }
        BrowserAccess::Ssh => "Opening URLs is disabled over SSH (press Y to copy).".into(),
        BrowserAccess::Headless => {
            "Opening URLs requires a desktop session (press Y to copy).".into()
        }
    }
}

fn open_url(url: &str) -> Result<()> {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let status = Command::new(program)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{program} exited with {status}").into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn access_with(macos: bool, values: &[(&str, &str)]) -> BrowserAccess {
        browser_access(macos, |name| {
            values
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).into())
        })
    }

    #[test]
    fn explicit_setting_can_disable_but_cannot_force_browser_opening() {
        for mode in ["off", "DiSaBlE", "NONE"] {
            assert_eq!(
                access_with(true, &[("RIMURU_LENS_OPEN_URL", mode)]),
                BrowserAccess::Disabled
            );
        }
        assert_eq!(
            access_with(
                false,
                &[
                    ("RIMURU_LENS_OPEN_URL", "OpEn"),
                    ("SSH_CONNECTION", "present")
                ]
            ),
            BrowserAccess::Ssh
        );
        assert_eq!(
            access_with(false, &[("RIMURU_LENS_OPEN_URL", "open")]),
            BrowserAccess::Headless
        );
        assert_eq!(
            access_with(
                true,
                &[
                    ("RIMURU_LENS_OPEN_URL", "unknown"),
                    ("SSH_TTY", "/dev/ttys1")
                ]
            ),
            BrowserAccess::Ssh
        );
    }

    #[test]
    fn any_nonempty_ssh_indicator_disables_browser_opening() {
        for indicator in ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"] {
            for macos in [true, false] {
                assert_eq!(
                    access_with(macos, &[(indicator, "present"), ("DISPLAY", ":0")]),
                    BrowserAccess::Ssh
                );
            }
        }
        assert_eq!(
            access_with(
                true,
                &[("SSH_CONNECTION", ""), ("SSH_CLIENT", ""), ("SSH_TTY", "")]
            ),
            BrowserAccess::Allowed
        );
    }

    #[test]
    fn linux_requires_a_display_and_local_macos_does_not() {
        assert_eq!(access_with(false, &[]), BrowserAccess::Headless);
        assert_eq!(
            access_with(false, &[("DISPLAY", ""), ("WAYLAND_DISPLAY", "")]),
            BrowserAccess::Headless
        );
        assert_eq!(
            access_with(false, &[("DISPLAY", ":0")]),
            BrowserAccess::Allowed
        );
        assert_eq!(
            access_with(false, &[("WAYLAND_DISPLAY", "wayland-0")]),
            BrowserAccess::Allowed
        );
        assert_eq!(access_with(true, &[]), BrowserAccess::Allowed);
    }

    #[test]
    fn opens_only_supported_urls_when_access_is_allowed() {
        for (access, reason) in [
            (BrowserAccess::Disabled, "RIMURU_LENS_OPEN_URL"),
            (BrowserAccess::Ssh, "over SSH"),
            (BrowserAccess::Headless, "requires a desktop session"),
        ] {
            let notice = activate_url("https://example.test", access, |_| {
                panic!("unexpected browser launch")
            });
            assert!(notice.contains(reason));
            assert!(notice.contains("press Y to copy"));
        }
        let url = "HTTP://example.test";
        assert_eq!(
            activate_url(url, BrowserAccess::Allowed, |target| {
                assert_eq!(target, url);
                Ok(())
            }),
            format!("Opened {url}")
        );
        assert!(
            activate_url(url, BrowserAccess::Allowed, |_| Err(
                "opener unavailable".into()
            ))
            .contains("press Y to copy")
        );
        assert!(
            activate_url(
                "mailto:help@example.test",
                BrowserAccess::Allowed,
                |_| panic!("unexpected browser launch")
            )
            .contains("support HTTP and HTTPS")
        );
    }
}
