//! Bring the existing window forward through the compositor.
//!
//! A Wayland client cannot focus or unminimize its own window: the
//! compositor drops the request. An app that wants its window back (a
//! notification click, a second launch) then closes the window and opens a
//! new one, which lands on the current workspace instead of taking the user
//! to the window where it was. niri and Hyprland can focus a window on
//! request through their command line tools, which switches to its
//! workspace, so nothing is closed or recreated (ZapFast #474). KWin can too,
//! through a script loaded over D-Bus; a window recreated there was placed
//! anew, in the middle of the screen, instead of where the user left it.
//!
//! Hyprland's `hyprctl dispatch` syntax changed to Lua in 0.56, so both
//! forms are sent, the Lua one first. Only a reply of `ok` counts: 0.56 exits
//! 0 with a warning when the window is gone, and rejects the old form.

/// Asks the compositor to focus this process's window, switching to its
/// workspace. Returns whether it did.
///
/// Under niri (`NIRI_SOCKET` set) this runs `niri msg --json windows` to
/// find the window by process id, then `niri msg action focus-window --id`.
/// Under Hyprland (`HYPRLAND_INSTANCE_SIGNATURE` set) it runs
/// `hyprctl clients -j`, then `hyprctl dispatch` in the Lua syntax of 0.56
/// and later, or in the older one if that is refused. Under KDE Plasma
/// (`KDE` in `XDG_CURRENT_DESKTOP`) it writes a KWin script to the private
/// runtime directory and loads, runs and unloads it with `dbus-send`; the
/// script unminimizes the process's window and activates it. It waits for them,
/// which takes a few milliseconds. `false` on any other compositor or
/// platform, or when the tool is missing (a Flatpak sandbox) or fails, so
/// the app falls back to what it did before: on Wayland, closing the window
/// and opening a new one.
pub fn raise_on_compositor() -> bool {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        let pid = std::process::id();
        if is_set(std::env::var_os("NIRI_SOCKET")) {
            linux::focus_on_niri(pid)
        } else if is_set(std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")) {
            linux::focus_on_hyprland(pid)
        } else if is_kde(std::env::var_os("XDG_CURRENT_DESKTOP")) {
            linux::focus_on_kwin(pid)
        } else {
            false
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    {
        false
    }
}

/// Whether a compositor's environment variable (`NIRI_SOCKET`,
/// `HYPRLAND_INSTANCE_SIGNATURE`) is set. An empty value counts as unset.
#[cfg(any(target_os = "linux", target_os = "freebsd", test))]
fn is_set(value: Option<std::ffi::OsString>) -> bool {
    value.is_some_and(|value| !value.is_empty())
}

/// Whether `XDG_CURRENT_DESKTOP`, a colon-separated list, names KDE.
#[cfg(any(target_os = "linux", target_os = "freebsd", test))]
fn is_kde(value: Option<std::ffi::OsString>) -> bool {
    value.is_some_and(|value| value.to_string_lossy().split(':').any(|name| name == "KDE"))
}

/// A KWin script that unminimizes and activates the normal windows of
/// process `pid`. KWin 6 names them `windowList`/`activeWindow`, KWin 5
/// `clientList`/`activeClient`.
#[cfg(any(target_os = "linux", target_os = "freebsd", test))]
fn kwin_script(pid: u32) -> String {
    format!(
        "const windows = workspace.windowList ? workspace.windowList() : workspace.clientList();
for (const w of windows) {{
    if (w.pid === {pid} && w.normalWindow) {{
        w.minimized = false;
        if (workspace.windowList) {{ workspace.activeWindow = w; }} else {{ workspace.activeClient = w; }}
    }}
}}
"
    )
}

/// The script id in `dbus-send --print-reply`'s answer to `loadScript`,
/// `-1` (a script of that name already loaded) refused.
#[cfg(any(target_os = "linux", target_os = "freebsd", test))]
fn kwin_script_id(reply: &[u8]) -> Option<u32> {
    String::from_utf8_lossy(reply)
        .split_whitespace()
        .skip_while(|word| *word != "int32")
        .nth(1)?
        .parse()
        .ok()
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
mod linux {
    use std::process::{Command, Stdio};

    pub(super) fn focus_on_niri(pid: u32) -> bool {
        let Ok(windows) = Command::new("niri")
            .args(["msg", "--json", "windows"])
            .stderr(Stdio::null())
            .output()
        else {
            return false;
        };
        let Some(id) = windows
            .status
            .success()
            .then(|| super::niri_window_id(&windows.stdout, pid))
            .flatten()
        else {
            return false;
        };
        Command::new("niri")
            .args(["msg", "action", "focus-window", "--id", &id.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    pub(super) fn focus_on_kwin(pid: u32) -> bool {
        // Only the runtime directory: it is the user's alone, and KWin reads
        // the script by path.
        let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty())
        else {
            return false;
        };
        let name = format!("fastframe-raise-{pid}");
        let path = std::path::Path::new(&runtime).join(format!("{name}.js"));
        if std::fs::write(&path, super::kwin_script(pid)).is_err() {
            return false;
        }
        let call = |object: &str, method: &str, args: &[&str]| {
            Command::new("dbus-send")
                .args([
                    "--session",
                    "--print-reply",
                    "--dest=org.kde.KWin",
                    object,
                    method,
                ])
                .args(args)
                .stderr(Stdio::null())
                .output()
                .ok()
                .filter(|reply| reply.status.success())
        };
        let unload = || {
            call(
                "/Scripting",
                "org.kde.kwin.Scripting.unloadScript",
                &[&format!("string:{name}")],
            )
        };
        // One left by a run that stopped short would refuse the new one.
        unload();
        let ran = call(
            "/Scripting",
            "org.kde.kwin.Scripting.loadScript",
            &[
                &format!("string:{}", path.display()),
                &format!("string:{name}"),
            ],
        )
        .and_then(|reply| super::kwin_script_id(&reply.stdout))
        .and_then(|id| {
            call(
                &format!("/Scripting/Script{id}"),
                "org.kde.kwin.Script.run",
                &[],
            )
        })
        .is_some();
        unload();
        let _ = std::fs::remove_file(&path);
        ran
    }

    pub(super) fn focus_on_hyprland(pid: u32) -> bool {
        let Ok(clients) = Command::new("hyprctl")
            .args(["clients", "-j"])
            .stderr(Stdio::null())
            .output()
        else {
            return false;
        };
        let Some(address) = clients
            .status
            .success()
            .then(|| super::hyprland_window_address(&clients.stdout, pid))
            .flatten()
        else {
            return false;
        };
        super::hyprland_focus_requests(&address)
            .iter()
            .any(|request| {
                Command::new("hyprctl")
                    .args(["dispatch", request])
                    .stderr(Stdio::null())
                    .output()
                    .is_ok_and(|reply| super::hyprland_dispatched(&reply.stdout))
            })
    }
}

/// The id of the window owned by process `pid` in `niri msg --json windows`.
#[cfg(any(target_os = "linux", target_os = "freebsd", test))]
fn niri_window_id(json: &[u8], pid: u32) -> Option<u64> {
    let windows: serde_json::Value = serde_json::from_slice(json).ok()?;
    windows
        .as_array()?
        .iter()
        .find(|window| window["pid"].as_u64() == Some(u64::from(pid)))?["id"]
        .as_u64()
}

/// The address of the window owned by process `pid` in `hyprctl clients -j`,
/// only when it is the hex number Hyprland prints, since it goes into a Lua
/// string.
#[cfg(any(target_os = "linux", target_os = "freebsd", test))]
fn hyprland_window_address(json: &[u8], pid: u32) -> Option<String> {
    let clients: serde_json::Value = serde_json::from_slice(json).ok()?;
    let address = clients
        .as_array()?
        .iter()
        .find(|client| client["pid"].as_u64() == Some(u64::from(pid)))?["address"]
        .as_str()?;
    let digits = address.strip_prefix("0x")?;
    (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| address.to_owned())
}

/// The `hyprctl dispatch` requests that focus the window at `address`: the
/// Lua syntax of Hyprland 0.56 and later, then the older one.
#[cfg(any(target_os = "linux", target_os = "freebsd", test))]
fn hyprland_focus_requests(address: &str) -> [String; 2] {
    [
        format!("hl.dsp.focus({{ window = \"address:{address}\" }})"),
        format!("focuswindow address:{address}"),
    ]
}

/// Whether Hyprland carried out a dispatch, which it answers with `ok`.
#[cfg(any(target_os = "linux", target_os = "freebsd", test))]
fn hyprland_dispatched(reply: &[u8]) -> bool {
    reply.trim_ascii() == b"ok"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn niri_window_id_finds_the_window_of_this_process() {
        let json = br#"[{"id":7,"pid":100},{"id":226,"pid":16363},{"id":9,"pid":null}]"#;
        assert_eq!(niri_window_id(json, 16363), Some(226));
        assert_eq!(niri_window_id(json, 1), None);
        assert_eq!(niri_window_id(b"not json", 1), None);
        assert_eq!(niri_window_id(br#"{"Err":"no"}"#, 100), None);
    }

    /// A window as niri prints it, with the fields around the two read.
    #[test]
    fn niri_window_id_reads_a_full_window() {
        let json = br#"[{"id":12,"title":"ZapFast","app_id":"zapfast","pid":4242,
            "workspace_id":3,"is_focused":false,"is_floating":false,"is_urgent":false}]"#;
        assert_eq!(niri_window_id(json, 4242), Some(12));
    }

    #[test]
    fn a_compositor_is_found_by_its_variable() {
        assert!(is_set(Some("/run/user/1000/niri.sock".into())));
        assert!(is_set(Some("efb50993_1793595380_1146209823".into())));
        assert!(!is_set(Some("".into())));
        assert!(!is_set(None));
    }

    #[test]
    fn kde_is_found_in_the_desktop_list() {
        assert!(is_kde(Some("KDE".into())));
        assert!(is_kde(Some("ubuntu:KDE".into())));
        assert!(!is_kde(Some("GNOME".into())));
        assert!(!is_kde(Some("KDEish".into())));
        assert!(!is_kde(None));
    }

    #[test]
    fn kwin_script_picks_this_process() {
        let script = kwin_script(4242);
        assert!(script.contains("w.pid === 4242 && w.normalWindow"));
        assert!(script.contains("workspace.activeWindow = w"));
    }

    /// Replies captured from `dbus-send --print-reply` on KWin 6.8.
    #[test]
    fn kwin_script_id_reads_the_reply() {
        let reply = b"method return time=1796261391.10 sender=:1.11 -> destination=:1.83666 serial=133187 reply_serial=2\n   int32 2\n";
        assert_eq!(kwin_script_id(reply), Some(2));
        assert_eq!(kwin_script_id(b"   int32 -1\n"), None);
        assert_eq!(kwin_script_id(b""), None);
    }

    #[test]
    fn hyprland_window_address_finds_the_window_of_this_process() {
        let json = br#"[{"address":"0x1","pid":100},{"address":"0x5556f889ce10","pid":16363},
            {"address":"0x2","pid":null}]"#;
        assert_eq!(
            hyprland_window_address(json, 16363).as_deref(),
            Some("0x5556f889ce10")
        );
        assert_eq!(hyprland_window_address(json, 1), None);
        assert_eq!(hyprland_window_address(b"not json", 1), None);
        assert_eq!(hyprland_window_address(b"[]", 100), None);
    }

    /// A client as Hyprland 0.56 prints it, with the fields around the two read.
    #[test]
    fn hyprland_window_address_reads_a_full_client() {
        let json = br#"[{"address":"0x5556f87d8c50","mapped":true,"hidden":false,"at":[2575,52],
            "size":[1250,1222],"workspace":{"id":3,"name":"3"},"floating":false,"monitor":1,
            "class":"zapfast","title":"ZapFast","initialClass":"zapfast","pid":1490936,
            "xwayland":false,"focusHistoryID":4}]"#;
        assert_eq!(
            hyprland_window_address(json, 1490936).as_deref(),
            Some("0x5556f87d8c50")
        );
    }

    /// The address is written into a Lua string, so only hex gets through.
    #[test]
    fn hyprland_window_address_refuses_anything_but_hex() {
        for address in [r#"0x1\" }) hl.exec(\"x"#, "0x", "1234", "0xabcg", ""] {
            let json = format!(r#"[{{"address":{},"pid":7}}]"#, serde_json::json!(address));
            assert_eq!(
                hyprland_window_address(json.as_bytes(), 7),
                None,
                "{address}"
            );
        }
        assert_eq!(
            hyprland_window_address(br#"[{"address":7,"pid":7}]"#, 7),
            None
        );
    }

    #[test]
    fn hyprland_focus_requests_try_lua_then_the_older_syntax() {
        assert_eq!(
            hyprland_focus_requests("0x5556f87d8c50"),
            [
                r#"hl.dsp.focus({ window = "address:0x5556f87d8c50" })"#.to_owned(),
                "focuswindow address:0x5556f87d8c50".to_owned(),
            ]
        );
    }

    /// Replies captured from `hyprctl dispatch` on Hyprland 0.56.2.
    #[test]
    fn only_ok_counts_as_dispatched() {
        assert!(hyprland_dispatched(b"ok\n"));
        assert!(hyprland_dispatched(b"ok"));
        // The Lua form, for a window that is gone: exit status 0.
        assert!(!hyprland_dispatched(
            b"warning: =[C]:-1: hl.focus: window not found\n"
        ));
        // The older form, which 0.56 refuses with exit status 7.
        assert!(!hyprland_dispatched(
            b"error: [string \"return hl.dispatch(focuswindow address:0x5556...\"]:1: ')' expected near 'address'\n"
        ));
        assert!(!hyprland_dispatched(b""));
    }
}
