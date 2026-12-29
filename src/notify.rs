#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
pub fn show_background_toast(title: &str, body: &str) {
    use std::os::windows::process::CommandExt;

    let title = title.to_string();
    let body = body.to_string();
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
        let mut cmd = std::process::Command::new("powershell.exe");
        cmd.creation_flags(CREATE_NO_WINDOW)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                script,
            ])
            .env("HUSTFY_TOAST_TITLE", title)
            .env("HUSTFY_TOAST_BODY", body)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let _ = hustfy_lib::state::run_command_with_timeout(
            &mut cmd,
            std::time::Duration::from_secs(15),
            "Windows toast",
        );
    });
}

#[cfg(not(windows))]
pub fn show_background_toast(_title: &str, _body: &str) {}
