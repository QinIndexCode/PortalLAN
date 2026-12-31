//! Centralized native desktop localization table (tray menu, OS dialogs,
//! shell context menu verb, and temporary LAN APK landing page copy).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopLocale {
    En,
    ZhCn,
}

impl DesktopLocale {
    pub fn from_raw(raw: &str) -> Self {
        if raw.trim().to_ascii_lowercase().starts_with("zh") {
            Self::ZhCn
        } else {
            Self::En
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::ZhCn => "zh-CN",
        }
    }
}

pub fn context_menu_verb(locale: &str) -> &'static str {
    match DesktopLocale::from_raw(locale) {
        DesktopLocale::ZhCn => "通过 PortalLAN 发送",
        DesktopLocale::En => "Send via PortalLAN",
    }
}

pub fn tray_labels(locale: &str) -> (&'static str, &'static str) {
    match DesktopLocale::from_raw(locale) {
        DesktopLocale::ZhCn => ("显示 PortalLAN", "退出"),
        DesktopLocale::En => ("Show PortalLAN", "Quit"),
    }
}

pub fn pick_files_labels(locale: &str) -> (&'static str, &'static str) {
    match DesktopLocale::from_raw(locale) {
        DesktopLocale::ZhCn => ("选择要发送的文件", "所有文件"),
        DesktopLocale::En => ("Choose files to send", "All Files"),
    }
}

pub fn pick_apk_dialog_labels(locale: &str) -> (&'static str, &'static str) {
    match DesktopLocale::from_raw(locale) {
        DesktopLocale::ZhCn => ("选择 Android APK 安装包", "所有文件"),
        DesktopLocale::En => ("Select Android APK file", "All Files"),
    }
}

pub fn pick_folder_default_title(locale: &str) -> &'static str {
    match DesktopLocale::from_raw(locale) {
        DesktopLocale::ZhCn => "选择文件夹",
        DesktopLocale::En => "Choose folder",
    }
}

pub fn shell_items_fallback(locale: &str, count: usize) -> String {
    match DesktopLocale::from_raw(locale) {
        DesktopLocale::ZhCn => format!("{count} 项"),
        DesktopLocale::En => format!("{count} item(s)"),
    }
}

pub struct ApkPageCopy {
    pub lang: &'static str,
    pub title: &'static str,
    pub subtitle: &'static str,
    pub ttl_label: &'static str,
    pub download_btn: &'static str,
    pub copy_btn: &'static str,
    pub copied_btn: &'static str,
    pub guide_title: &'static str,
    pub guide_step_1: &'static str,
    pub guide_step_2: &'static str,
    pub footer_label: &'static str,
    pub verify_tag: &'static str,
}

pub fn apk_page_copy(is_zh: bool, verified: bool) -> ApkPageCopy {
    if is_zh {
        ApkPageCopy {
            lang: "zh-CN",
            title: "Android 客户端",
            subtitle: if verified {
                "官方校验后经局域网直传。"
            } else {
                "本地 APK 经可信局域网直传，请核对摘要。"
            },
            ttl_label: "剩余",
            download_btn: "下载 APK",
            copy_btn: "复制",
            copied_btn: "已复制",
            guide_title: "安装说明",
            guide_step_1: "1. 下载后打开，首次需允许「安装未知应用」。",
            guide_step_2: "2. 覆盖安装自动校验签名，保留已配对设备。",
            footer_label: "可信局域网临时通道",
            verify_tag: if verified { "SHA-256" } else { "本地校验" },
        }
    } else {
        ApkPageCopy {
            lang: "en",
            title: "Android App",
            subtitle: if verified {
                "Verified from GitHub Releases and served over LAN."
            } else {
                "Served over your trusted LAN. Verify the digest below."
            },
            ttl_label: "TTL",
            download_btn: "Download APK",
            copy_btn: "Copy",
            copied_btn: "Copied",
            guide_title: "Install guide",
            guide_step_1: "1. Open the downloaded APK and allow unknown apps if prompted.",
            guide_step_2: "2. Overwriting preserves paired devices and checks the signing key.",
            footer_label: "Temporary trusted LAN link",
            verify_tag: if verified { "SHA-256" } else { "Local SHA" },
        }
    }
}
