#[cfg(windows)]
pub fn show_background_toast(title: &str, body: &str) {
    use std::collections::VecDeque;
    use std::os::windows::process::CommandExt;
    use std::sync::{Mutex, OnceLock};

    fn strip_xml_ctrl(s: &str) -> String {
        s.chars()
            .filter(|&c| {
                let u = c as u32;
                u == 0x9 || u == 0xA || u == 0xD || u >= 0x20
            })
            .collect()
    }

    type PendingToast = (bool, VecDeque<(String, String)>);
    static PENDING: OnceLock<Mutex<PendingToast>> = OnceLock::new();
    let state = PENDING.get_or_init(|| Mutex::new((false, VecDeque::new())));
    let clean_t = strip_xml_ctrl(title);
    let clean_b = strip_xml_ctrl(body);
    {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.1.len() >= 8 {
            guard.1.pop_front();
        }
        guard.1.push_back((clean_t, clean_b));
        if guard.0 {
            return;
        }
        guard.0 = true;
    }

    std::thread::spawn(move || {
        let script = r#"
try {
    [Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null
    [Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] | Out-Null
    $t = [System.Security.SecurityElement]::Escape($env:HUSTFY_TOAST_TITLE)
    $b = [System.Security.SecurityElement]::Escape($env:HUSTFY_TOAST_BODY)
    $xml = New-Object Windows.Data.Xml.Dom.XmlDocument
    $xml.LoadXml("<toast><visual><binding template='ToastText02'><text id='1'>$t</text><text id='2'>$b</text></binding></visual></toast>")
    $toast = [Windows.UI.Notifications.ToastNotification]::new($xml)
    $appId = '{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe'
    [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($appId).Show($toast)
} catch {}
"#;
        loop {
            let next = {
                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                match guard.1.pop_front() {
                    Some(msg) => msg,
                    None => {
                        guard.0 = false;
                        return;
                    }
                }
            };
            let mut cmd = std::process::Command::new("powershell.exe");
            cmd.creation_flags(hustfy_lib::state::CREATE_NO_WINDOW)
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-WindowStyle",
                    "Hidden",
                    "-Command",
                    script,
                ])
                .env("HUSTFY_TOAST_TITLE", next.0)
                .env("HUSTFY_TOAST_BODY", next.1);
            let _ = hustfy_lib::state::run_command_with_timeout(
                &mut cmd,
                std::time::Duration::from_secs(15),
                "Windows toast",
            );
        }
    });
}

#[cfg(not(windows))]
pub fn show_background_toast(_title: &str, _body: &str) {}
