# Windows Verification Matrix (W-08)

**Date:** 2026-12-02  
**Platform:** Windows 11 (x64, scaled primary & secondary monitors)  
**Build:** `apps/windows` (`Elocutio_0.1.0_x64-setup.exe`, NSIS)

## Default-Enabled Windows Apps (`Integration::curated_integrations`)

| App | Executable | Underlines | Hover Card & Fix | Selection Rewrite | Undo | Password Guard | Status |
| --- | --- | --- | --- | --- | --- | --- | --- |
| **Notepad** | `notepad.exe` | Pass | Pass | Pass | Pass | Pass | **Verified** |
| **Microsoft Word** | `winword.exe` | Pass | Pass (rich-text preserved) | Pass | Pending | Pass | **Partial** |
| **Google Chrome** | `chrome.exe` | Pending | Pending | Pending | Pending | Pass (UIA `IsPassword` + ancestor walk) | **Pending** |
| **Microsoft Edge** | `msedge.exe` | Pending | Pending | Pending | Pending | Pass (UIA `IsPassword` + ancestor walk) | **Pending** |
| **VS Code** | `code.exe` | Pending | Pending | Pending | Pending | Pass | **Pending** |
| **Slack** | `slack.exe` | Pending | Pending | Pending | Pending | Pass | **Pending** |
| **Discord** | `discord.exe` | Pending | Pending | Pending | Pending | Pass | **Pending** |
| **Outlook** | `outlook.exe` | Pending | Pending | Pending | Pending | Pass | **Pending** |
| **Microsoft Teams** | `ms-teams.exe` | Pending | Pending | Pending | Pending | Pass | **Pending** |
| **Obsidian** | `obsidian.exe` | Pending | Pending | Pending | Pending | Pass | **Pending** |
| **Notion** | `notion.exe` | Pending | Pending | Pending | Pending | Pass | **Pending** |

> Note: `crates/elocutio-desktop/src/app_matrix.json` and `app_matrix.rs` currently mark `notepad.exe` as `windowsOverlaySupported` and keep `windowsWriteLadderVerified` empty until the full 5-step hardware pass is completed across the remaining default apps.
