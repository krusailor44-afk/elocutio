use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Integration {
    pub bundle_id: String,
    pub enabled: bool,
}

const WINDOWS_DEFAULT_IGNORED_EXES: &[&str] = &[
    "searchhost",
    "shellexperiencehost",
    "startmenuexperiencehost",
    "windowsterminal",
    "explorer",
];

impl Integration {
    /// Returns `true` for Windows shell/system executables that should not be auto-added or
    /// monitored by default (for example `SearchHost.exe`, `ShellExperienceHost.exe`,
    /// `StartMenuExperienceHost.exe`, `WindowsTerminal.exe`, and `explorer.exe`).
    pub fn is_default_ignored(bundle_id: &str) -> bool {
        let trimmed = bundle_id.trim();
        if trimmed.is_empty() {
            return false;
        }
        let file_name = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
        let lower = file_name.to_ascii_lowercase();
        let stem = if let Some(stripped) = lower.strip_suffix(".exe") {
            stripped
        } else if !lower.contains('.') {
            lower.as_str()
        } else {
            return false;
        };
        WINDOWS_DEFAULT_IGNORED_EXES.contains(&stem)
    }

    pub fn curated_integrations() -> Vec<Self> {
        #[cfg(target_os = "macos")]
        let integrations = [
            "com.apple.TextEdit",
            "com.apple.mail",
            "com.apple.MobileSMS",
            "com.apple.Notes",
            "com.apple.Safari",
            "com.google.Chrome",
            "com.brave.Browser",
            "com.microsoft.edgemac",
            "company.thebrowser.Browser",
            "org.mozilla.firefox",
            "com.tinyspeck.slackmacgap",
            "com.hnc.Discord",
            "com.bloombuilt.dayone-mac",
            "com.microsoft.Word",
            "com.microsoft.Outlook",
            "com.microsoft.teams2",
            "com.microsoft.teams",
            "com.microsoft.VSCode",
            "com.google.antigravity",
            "com.anthropic.claudefordesktop",
            "com.deepseek.dsh",
            "notion.id",
            "md.obsidian",
            "com.linear",
        ];

        #[cfg(target_os = "windows")]
        let integrations = [
            "notepad.exe",
            "chrome.exe",
            "msedge.exe",
            "code.exe",
            "slack.exe",
            "discord.exe",
            "winword.exe",
            "outlook.exe",
            "teams.exe",
            "obsidian.exe",
            "notion.exe",
        ];

        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let integrations: [&str; 0] = [];

        integrations
            .into_iter()
            .map(|bundle_id| Integration {
                bundle_id: bundle_id.to_string(),
                enabled: true,
            })
            .collect()
    }
}
