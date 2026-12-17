//! Languages of the tray, the settings window and the info window.
//!
//! Every text is a `Key` with one translation per `Lang`; a key missing a
//! translation does not compile. Log lines, config keys and errors that go
//! to the log stay in English.
//!
//! The language in use is a process wide value: `set` it once it is known
//! (the relay does on start and when the config file changes it) and read
//! texts with `tr`. Code that already holds a `Lang`, like the tray, uses
//! `Key::text` and does not depend on the global.

use std::sync::atomic::{AtomicU8, Ordering};

/// A language the texts are translated to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Lang {
    En,
    Ko,
    Ja,
    ZhCn,
    ZhTw,
    De,
    Fr,
    Es,
}

impl Lang {
    pub const ALL: [Lang; 8] = [
        Lang::En,
        Lang::Ko,
        Lang::Ja,
        Lang::ZhCn,
        Lang::ZhTw,
        Lang::De,
        Lang::Fr,
        Lang::Es,
    ];

    /// The value of the `language` key: "en", "zh-CN" and so on.
    pub fn code(self) -> &'static str {
        match self {
            Lang::En => "en",
            Lang::Ko => "ko",
            Lang::Ja => "ja",
            Lang::ZhCn => "zh-CN",
            Lang::ZhTw => "zh-TW",
            Lang::De => "de",
            Lang::Fr => "fr",
            Lang::Es => "es",
        }
    }

    /// The name of the language in itself, for the language list.
    pub fn native_name(self) -> &'static str {
        match self {
            Lang::En => "English",
            Lang::Ko => "한국어",
            Lang::Ja => "日本語",
            Lang::ZhCn => "简体中文",
            Lang::ZhTw => "繁體中文",
            Lang::De => "Deutsch",
            Lang::Fr => "Français",
            Lang::Es => "Español",
        }
    }

    /// True for languages egui's built-in fonts cannot draw.
    pub fn needs_cjk_font(self) -> bool {
        matches!(self, Lang::Ko | Lang::Ja | Lang::ZhCn | Lang::ZhTw)
    }

    fn index(self) -> usize {
        self as usize
    }

    fn from_index(i: u8) -> Lang {
        Lang::ALL.get(usize::from(i)).copied().unwrap_or(Lang::En)
    }
}

/// The `language` setting: the system language or a fixed one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Choice {
    #[default]
    Auto,
    Lang(Lang),
}

impl Choice {
    /// "auto", "en", "zh-CN" and so on, as the config file holds it.
    pub fn as_str(self) -> &'static str {
        match self {
            Choice::Auto => "auto",
            Choice::Lang(l) => l.code(),
        }
    }

    /// The language to show: for `Auto` the system language.
    pub fn resolve(self) -> Lang {
        match self {
            Choice::Auto => detect(),
            Choice::Lang(l) => l,
        }
    }
}

/// "auto, en, ko, ja, zh-CN, zh-TW, de, fr, es".
pub fn choices_list() -> String {
    std::iter::once("auto")
        .chain(Lang::ALL.iter().map(|l| l.code()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Parses the value of `language`, written exactly as `choices_list` does.
pub fn parse_choice(name: &str, raw: &str) -> Result<Choice, String> {
    if raw == "auto" {
        return Ok(Choice::Auto);
    }
    Lang::ALL
        .into_iter()
        .find(|l| l.code() == raw)
        .map(Choice::Lang)
        .ok_or_else(|| format!("{name} must be one of {}, got {raw}", choices_list()))
}

/// The language of a locale name such as "ko_KR.UTF-8", "zh_TW", "de-AT" or
/// "fr_FR@euro". Chinese goes by region: Taiwan, Hong Kong and Macau get
/// traditional, everything else simplified. Languages without a
/// translation get English.
pub fn from_locale(locale: &str) -> Lang {
    let name = locale.split(['.', '@']).next().unwrap_or("");
    let mut parts = name.split(['_', '-']);
    let lang = parts.next().unwrap_or("").to_ascii_lowercase();
    let rest: Vec<String> = parts.map(|p| p.to_ascii_lowercase()).collect();
    match lang.as_str() {
        "ko" => Lang::Ko,
        "ja" => Lang::Ja,
        "de" => Lang::De,
        "fr" => Lang::Fr,
        "es" => Lang::Es,
        "zh" => {
            let traditional = rest
                .iter()
                .any(|p| matches!(p.as_str(), "tw" | "hk" | "mo" | "hant"));
            if traditional { Lang::ZhTw } else { Lang::ZhCn }
        }
        _ => Lang::En,
    }
}

/// The system language from POSIX locale variables: the first of
/// `LC_ALL`, `LC_MESSAGES` and `LANG` that is set to something other than
/// an empty value, "C" or "POSIX" decides. None set gives English.
pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Lang {
    env_locale(get).map_or(Lang::En, |l| from_locale(&l))
}

/// The locale `from_env` goes by, `None` when no variable names one.
pub fn env_locale(get: impl Fn(&str) -> Option<String>) -> Option<String> {
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        let Some(value) = get(var) else { continue };
        let base = value.split(['.', '@']).next().unwrap_or("");
        if base.is_empty() || base == "C" || base == "POSIX" {
            continue;
        }
        return Some(value);
    }
    None
}

/// The language of a Windows LANGID, as `GetUserDefaultUILanguage`
/// returns it: the primary language in the low 10 bits, the region above.
pub fn from_langid(langid: u16) -> Lang {
    const LANG_CHINESE: u16 = 0x04;
    const LANG_GERMAN: u16 = 0x07;
    const LANG_SPANISH: u16 = 0x0a;
    const LANG_FRENCH: u16 = 0x0c;
    const LANG_JAPANESE: u16 = 0x11;
    const LANG_KOREAN: u16 = 0x12;
    const SUBLANG_CHINESE_TRADITIONAL: u16 = 0x01;
    const SUBLANG_CHINESE_HONGKONG: u16 = 0x03;
    const SUBLANG_CHINESE_MACAU: u16 = 0x05;
    let primary = langid & 0x3ff;
    let sub = langid >> 10;
    match primary {
        LANG_KOREAN => Lang::Ko,
        LANG_JAPANESE => Lang::Ja,
        LANG_GERMAN => Lang::De,
        LANG_FRENCH => Lang::Fr,
        LANG_SPANISH => Lang::Es,
        LANG_CHINESE => match sub {
            SUBLANG_CHINESE_TRADITIONAL | SUBLANG_CHINESE_HONGKONG | SUBLANG_CHINESE_MACAU => {
                Lang::ZhTw
            }
            _ => Lang::ZhCn,
        },
        _ => Lang::En,
    }
}

/// The language the user runs the desktop in.
#[cfg(windows)]
pub fn detect() -> Lang {
    use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
    // SAFETY: plain call without arguments.
    from_langid(unsafe { GetUserDefaultUILanguage() })
}

/// The language the user runs the desktop in: the locale variables when
/// set (a terminal sets them), else the first of the preferred languages
/// in System Settings, as an app started from the Finder or at login has
/// no locale variables.
#[cfg(target_os = "macos")]
pub fn detect() -> Lang {
    env_locale(|var| std::env::var(var).ok())
        .or_else(macos::preferred_language)
        .map_or(Lang::En, |l| from_locale(&l))
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::{CStr, c_char, c_void};

    type CfRef = *const c_void;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFLocaleCopyPreferredLanguages() -> CfRef;
        fn CFArrayGetCount(array: CfRef) -> isize;
        fn CFArrayGetValueAtIndex(array: CfRef, index: isize) -> CfRef;
        fn CFStringGetCString(s: CfRef, buf: *mut c_char, size: isize, encoding: u32) -> u8;
        fn CFRelease(cf: CfRef);
    }

    const UTF8: u32 = 0x0800_0100;

    /// The user's first preferred language, such as "ko-KR" or "zh-Hant-TW".
    pub fn preferred_language() -> Option<String> {
        // SAFETY: the array is released below; the string in it is only
        // read while the array holds it.
        unsafe {
            let langs = CFLocaleCopyPreferredLanguages();
            if langs.is_null() {
                return None;
            }
            let mut out = None;
            if CFArrayGetCount(langs) > 0 {
                let first = CFArrayGetValueAtIndex(langs, 0);
                let mut buf = [0 as c_char; 64];
                if !first.is_null()
                    && CFStringGetCString(first, buf.as_mut_ptr(), buf.len() as isize, UTF8) != 0
                {
                    out = Some(CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned());
                }
            }
            CFRelease(langs);
            out
        }
    }
}

/// The language the user runs the desktop in.
#[cfg(not(any(windows, target_os = "macos")))]
pub fn detect() -> Lang {
    from_env(|var| std::env::var(var).ok())
}

static CURRENT: AtomicU8 = AtomicU8::new(0);

/// Makes `lang` the language `tr` answers in.
pub fn set(lang: Lang) {
    CURRENT.store(lang as u8, Ordering::Relaxed);
}

/// The language set last; English before any `set`.
pub fn current() -> Lang {
    Lang::from_index(CURRENT.load(Ordering::Relaxed))
}

/// The text of `key` in the current language.
pub fn tr(key: Key) -> &'static str {
    key.text(current())
}

/// Puts values into the `{name}` places of a text.
pub fn fill(text: &str, values: &[(&str, &dyn std::fmt::Display)]) -> String {
    let mut out = text.to_string();
    for (name, value) in values {
        out = out.replace(&format!("{{{name}}}"), &value.to_string());
    }
    out
}

macro_rules! texts {
    ($(
        $(#[$doc:meta])*
        $key:ident => [$en:expr, $ko:expr, $ja:expr, $zh_cn:expr, $zh_tw:expr, $de:expr, $fr:expr, $es:expr $(,)?],
    )*) => {
        /// A text of the tray or a window. Values go into
        /// `{name}` places with `fill`.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum Key {
            $($(#[$doc])* $key,)*
        }

        impl Key {
            pub const ALL: &[Key] = &[$(Key::$key,)*];

            /// The text in `lang`.
            pub fn text(self, lang: Lang) -> &'static str {
                let all: [&'static str; 8] = match self {
                    $(Key::$key => [$en, $ko, $ja, $zh_cn, $zh_tw, $de, $fr, $es],)*
                };
                all[lang.index()]
            }
        }
    };
}

texts! {
    // The tray: states, menu and the lines below the tooltip title.

    StateWaiting => [
        "Waiting for client",
        "클라이언트 기다리는 중",
        "クライアント待機中",
        "等待客户端",
        "等待用戶端",
        "Warte auf Client",
        "En attente du client",
        "Esperando al cliente",
    ],
    StateConnected => [
        "Connected",
        "연결됨",
        "接続済み",
        "已连接",
        "已連線",
        "Verbunden",
        "Connecté",
        "Conectado",
    ],
    StateUnreachable => [
        "Upstream unreachable",
        "서버에 연결할 수 없음",
        "サーバーに接続できません",
        "无法连接服务器",
        "無法連線伺服器",
        "Server nicht erreichbar",
        "Serveur injoignable",
        "Servidor inaccesible",
    ],
    StateConfigError => [
        "Config error",
        "설정 오류",
        "設定エラー",
        "配置错误",
        "設定錯誤",
        "Konfigurationsfehler",
        "Erreur de configuration",
        "Error de configuración",
    ],
    // The same states, short, for the one status line of the menu.
    StateShortConnected => [
        "Connected",
        "연결됨",
        "接続中",
        "已连接",
        "已連線",
        "Verbunden",
        "Connecté",
        "Conectado",
    ],
    StateShortWaiting => [
        "Waiting",
        "대기 중",
        "待機中",
        "等待中",
        "等待中",
        "Wartet",
        "En attente",
        "Esperando",
    ],
    StateShortUnreachable => [
        "No server",
        "서버 없음",
        "サーバーなし",
        "无服务器",
        "無伺服器",
        "Kein Server",
        "Aucun serveur",
        "Sin servidor",
    ],
    StateShortConfigError => [
        "Config error",
        "설정 오류",
        "設定エラー",
        "配置错误",
        "設定錯誤",
        "Konfig-Fehler",
        "Erreur de config",
        "Error de config",
    ],
    MenuSettings => [
        "Settings...",
        "설정...",
        "設定...",
        "设置...",
        "設定...",
        "Einstellungen...",
        "Paramètres...",
        "Configuración...",
    ],
    MenuInfo => [
        "Info...",
        "정보...",
        "情報...",
        "信息...",
        "資訊...",
        "Info...",
        "Infos...",
        "Información...",
    ],
    MenuTrace => [
        "Record trace",
        "트레이스 기록",
        "トレースを記録",
        "记录跟踪",
        "記錄追蹤",
        "Trace aufzeichnen",
        "Enregistrer une trace",
        "Grabar traza",
    ],
    MenuReconnectClipboard => [
        "Reconnect clipboard",
        "클립보드 다시 연결",
        "クリップボードを再接続",
        "重新连接剪贴板",
        "重新連線剪貼簿",
        "Zwischenablage neu verbinden",
        "Reconnecter le presse-papiers",
        "Reconectar el portapapeles",
    ],
    /// `{version}`: the newer release, "0.4.0".
    MenuUpdate => [
        "Update to v{version}",
        "v{version}(으)로 업데이트",
        "v{version} に更新",
        "更新到 v{version}",
        "更新至 v{version}",
        "Auf v{version} aktualisieren",
        "Mettre à jour vers v{version}",
        "Actualizar a v{version}",
    ],
    LineUpdateAvailable => [
        "Update available: v{version}",
        "업데이트 있음: v{version}",
        "アップデートあり: v{version}",
        "有可用更新：v{version}",
        "有可用更新：v{version}",
        "Update verfügbar: v{version}",
        "Mise à jour disponible : v{version}",
        "Actualización disponible: v{version}",
    ],
    LineUpdateInstalling => [
        "Installing update v{version}...",
        "업데이트 v{version} 설치 중...",
        "アップデート v{version} をインストール中...",
        "正在安装更新 v{version}...",
        "正在安裝更新 v{version}...",
        "Update v{version} wird installiert...",
        "Installation de la mise à jour v{version}...",
        "Instalando la actualización v{version}...",
    ],
    /// `{why}` stays in English.
    LineUpdateFailed => [
        "Update failed: {why}",
        "업데이트 실패: {why}",
        "アップデート失敗: {why}",
        "更新失败：{why}",
        "更新失敗：{why}",
        "Update fehlgeschlagen: {why}",
        "Échec de la mise à jour : {why}",
        "Error de actualización: {why}",
    ],
    MenuInstall => [
        "Install...",
        "설치...",
        "インストール...",
        "安装...",
        "安裝...",
        "Installieren...",
        "Installer...",
        "Instalar...",
    ],
    MenuUninstall => [
        "Uninstall...",
        "제거...",
        "アンインストール...",
        "卸载...",
        "解除安裝...",
        "Deinstallieren...",
        "Désinstaller...",
        "Desinstalar...",
    ],
    MenuQuit => [
        "Quit",
        "종료",
        "終了",
        "退出",
        "結束",
        "Beenden",
        "Quitter",
        "Salir",
    ],
    /// `{signal}`: what adaptive mode measures.
    LineSignal => [
        "Signal: {signal}",
        "측정 대상: {signal}",
        "計測対象: {signal}",
        "监测对象：{signal}",
        "監測對象：{signal}",
        "Signal: {signal}",
        "Signal : {signal}",
        "Señal: {signal}",
    ],
    /// `{file}`: the trace being recorded.
    LineTrace => [
        "Trace: {file}",
        "트레이스: {file}",
        "トレース: {file}",
        "跟踪：{file}",
        "追蹤：{file}",
        "Trace: {file}",
        "Trace : {file}",
        "Traza: {file}",
    ],
    /// `{error}`: the error itself stays in English.
    LineError => [
        "Error: {error}",
        "오류: {error}",
        "エラー: {error}",
        "错误：{error}",
        "錯誤：{error}",
        "Fehler: {error}",
        "Erreur : {error}",
        "Error: {error}",
    ],
    ClipOff => [
        "Clipboard: off",
        "클립보드: 꺼짐",
        "クリップボード: オフ",
        "剪贴板：关闭",
        "剪貼簿：關閉",
        "Zwischenablage: aus",
        "Presse-papiers : désactivé",
        "Portapapeles: desactivado",
    ],
    ClipOpening => [
        "Clipboard: opening",
        "클립보드: 여는 중",
        "クリップボード: 接続中",
        "剪贴板：正在打开",
        "剪貼簿：正在開啟",
        "Zwischenablage: wird geöffnet",
        "Presse-papiers : ouverture",
        "Portapapeles: abriendo",
    ],
    ClipWaiting => [
        "Clipboard: waiting for permission",
        "클립보드: 허용 기다리는 중",
        "クリップボード: 許可待ち",
        "剪贴板：等待授权",
        "剪貼簿：等待授權",
        "Zwischenablage: wartet auf Erlaubnis",
        "Presse-papiers : en attente d'autorisation",
        "Portapapeles: esperando permiso",
    ],
    ClipReady => [
        "Clipboard: ready",
        "클립보드: 사용 가능",
        "クリップボード: 準備完了",
        "剪贴板：就绪",
        "剪貼簿：就緒",
        "Zwischenablage: bereit",
        "Presse-papiers : prêt",
        "Portapapeles: listo",
    ],
    /// `{why}` stays in English.
    ClipReconnecting => [
        "Clipboard: reconnecting: {why}",
        "클립보드: 다시 연결하는 중: {why}",
        "クリップボード: 再接続中: {why}",
        "剪贴板：正在重新连接：{why}",
        "剪貼簿：正在重新連線：{why}",
        "Zwischenablage: verbindet neu: {why}",
        "Presse-papiers : reconnexion : {why}",
        "Portapapeles: reconectando: {why}",
    ],
    /// `{why}` stays in English.
    ClipStopped => [
        "Clipboard: stopped: {why}",
        "클립보드: 멈춤: {why}",
        "クリップボード: 停止: {why}",
        "剪贴板：已停止：{why}",
        "剪貼簿：已停止：{why}",
        "Zwischenablage: angehalten: {why}",
        "Presse-papiers : arrêté : {why}",
        "Portapapeles: detenido: {why}",
    ],

    // The settings window.

    WindowTitle => [
        "synergy-middle settings",
        "synergy-middle 설정",
        "synergy-middle の設定",
        "synergy-middle 设置",
        "synergy-middle 設定",
        "synergy-middle-Einstellungen",
        "Paramètres de synergy-middle",
        "Configuración de synergy-middle",
    ],
    SectionGeneral => [
        "General",
        "일반",
        "全般",
        "常规",
        "一般",
        "Allgemein",
        "Général",
        "General",
    ],
    LanguageSummary => [
        "Language of the settings window and the tray.",
        "설정 창과 트레이의 언어.",
        "設定ウィンドウとトレイの言語。",
        "设置窗口和托盘的语言。",
        "設定視窗和系統匣的語言。",
        "Sprache des Einstellungsfensters und der Leiste.",
        "Langue de cette fenêtre et de la barre.",
        "Idioma de esta ventana y de la bandeja.",
    ],
    UpdateSummary => [
        "Look for new releases once a day.",
        "하루에 한 번 새 릴리스를 확인합니다.",
        "1日に1回新しいリリースを確認します。",
        "每天检查一次新版本。",
        "每天檢查一次新版本。",
        "Einmal täglich nach neuen Versionen suchen.",
        "Chercher une nouvelle version une fois par jour.",
        "Buscar versiones nuevas una vez al día.",
    ],
    UpdateHelp => [
        "notify: a minute after start and then once a day, ask GitHub for the latest release and offer a newer one in the tray menu and the info window. Nothing is installed until you choose it. off: check only when asked in the info window.",
        "notify: 시작 1분 뒤와 그 뒤 하루에 한 번 GitHub 에서 최신 릴리스를 확인하고, 더 새 버전이 있으면 트레이 메뉴와 정보 창에 알립니다. 직접 고르기 전에는 아무것도 설치하지 않습니다. off: 정보 창에서 요청할 때만 확인합니다.",
        "notify: 起動の1分後とその後1日に1回、GitHub で最新リリースを確認し、新しい版があればトレイメニューと情報ウィンドウに表示します。選ぶまでは何もインストールしません。off: 情報ウィンドウで求めたときだけ確認します。",
        "notify：启动 1 分钟后及之后每天一次，向 GitHub 查询最新版本，有更新时在托盘菜单和信息窗口中提示。在你选择之前不会安装任何内容。off：仅在信息窗口中请求时检查。",
        "notify：啟動 1 分鐘後及之後每天一次，向 GitHub 查詢最新版本，有更新時在系統匣選單和資訊視窗中提示。在你選擇之前不會安裝任何內容。off：僅在資訊視窗中要求時檢查。",
        "notify: eine Minute nach dem Start und danach einmal täglich bei GitHub nach der neuesten Version fragen und eine neuere im Tray-Menü und im Infofenster anbieten. Installiert wird erst, wenn Sie es wählen. off: nur prüfen, wenn im Infofenster angefordert.",
        "notify : une minute après le démarrage puis une fois par jour, demander à GitHub la dernière version et proposer une version plus récente dans le menu de la barre et la fenêtre d'infos. Rien n'est installé avant que vous ne le choisissiez. off : vérifier seulement à la demande dans la fenêtre d'infos.",
        "notify: un minuto después de iniciar y luego una vez al día, consultar a GitHub la última versión y ofrecer una más nueva en el menú de la bandeja y la ventana de información. No se instala nada hasta que lo elija. off: comprobar solo cuando se pida en la ventana de información.",
    ],
    SectionConnection => [
        "Connection",
        "연결",
        "接続",
        "连接",
        "連線",
        "Verbindung",
        "Connexion",
        "Conexión",
    ],
    SectionCursor => [
        "Cursor",
        "커서",
        "カーソル",
        "光标",
        "游標",
        "Cursor",
        "Curseur",
        "Cursor",
    ],
    SectionClipboard => [
        "Clipboard",
        "클립보드",
        "クリップボード",
        "剪贴板",
        "剪貼簿",
        "Zwischenablage",
        "Presse-papiers",
        "Portapapeles",
    ],
    UpstreamSummary => [
        "The Synergy server, as HOST:PORT.",
        "Synergy 서버, HOST:PORT 형식.",
        "Synergy サーバー (HOST:PORT)。",
        "Synergy 服务器，格式为 HOST:PORT。",
        "Synergy 伺服器，格式為 HOST:PORT。",
        "Der Synergy-Server, als HOST:PORT.",
        "Le serveur Synergy, au format HOST:PORT.",
        "El servidor Synergy, como HOST:PORT.",
    ],
    ListenSummary => [
        "Point the Synergy client here.",
        "Synergy 클라이언트가 여기로 접속하게 하세요.",
        "Synergy クライアントの接続先にします。",
        "让 Synergy 客户端连接到这里。",
        "讓 Synergy 用戶端連線到這裡。",
        "Den Synergy-Client hierhin verbinden.",
        "Faites pointer le client Synergy ici.",
        "Apunte el cliente Synergy aquí.",
    ],
    AdaptiveSummary => [
        "Follows the client's backlog.",
        "클라이언트의 밀린 입력에 맞춥니다.",
        "クライアントの滞留に合わせます。",
        "根据客户端的积压调整。",
        "依用戶端的積壓調整。",
        "Folgt dem Rückstau des Clients.",
        "Suit le retard du client.",
        "Sigue la acumulación del cliente.",
    ],
    FixedSummary => [
        "Always the same rate.",
        "항상 같은 레이트.",
        "常に同じレート。",
        "始终使用同一回报率。",
        "始終使用同一回報率。",
        "Immer dieselbe Rate.",
        "Toujours le même taux.",
        "Siempre la misma tasa.",
    ],
    PollingRateSummary => [
        "Most cursor moves sent per second.",
        "초당 보내는 최대 커서 이동 수.",
        "毎秒送るカーソル移動の上限。",
        "每秒最多发送的光标移动次数。",
        "每秒最多送出的游標移動次數。",
        "Höchstzahl Cursorbewegungen pro Sekunde.",
        "Déplacements du curseur par seconde, au plus.",
        "Máximo de movimientos del cursor por segundo.",
    ],
    MinSummary => [
        "The lowest rate adaptive mode picks.",
        "adaptive 모드가 고르는 가장 낮은 레이트.",
        "adaptive モードが選ぶ最低レート。",
        "adaptive 模式选用的最低回报率。",
        "adaptive 模式選用的最低回報率。",
        "Die niedrigste Rate, die adaptive wählt.",
        "Le taux le plus bas que choisit adaptive.",
        "La tasa más baja que elige adaptive.",
    ],
    MaxSummary => [
        "The highest rate adaptive mode picks.",
        "adaptive 모드가 고르는 가장 높은 레이트.",
        "adaptive モードが選ぶ最高レート。",
        "adaptive 模式选用的最高回报率。",
        "adaptive 模式選用的最高回報率。",
        "Die höchste Rate, die adaptive wählt.",
        "Le taux le plus haut que choisit adaptive.",
        "La tasa más alta que elige adaptive.",
    ],
    SmoothingSummary => [
        "Evens out bursts, up to two ticks late.",
        "몰린 이동을 고르게, 최대 두 틱 늦게.",
        "まとまった移動を均等に、最大 2 ティック遅れ。",
        "均匀分摊成批的移动，最多延后两个周期。",
        "平均分攤成批的移動，最多延後兩個週期。",
        "Glättet Schübe, bis zu zwei Takte später.",
        "Lisse les rafales, deux cycles de retard au plus.",
        "Suaviza las ráfagas, hasta dos ciclos tarde.",
    ],
    ClipboardSummary => [
        "Text, HTML and images, to and from the server.",
        "텍스트·HTML·이미지를 서버와 주고받습니다.",
        "テキスト・HTML・画像をサーバーとやり取りします。",
        "与服务器互传文本、HTML 和图片。",
        "與伺服器互傳文字、HTML 和圖片。",
        "Text, HTML und Bilder mit dem Server austauschen.",
        "Texte, HTML et images, échangés avec le serveur.",
        "Texto, HTML e imágenes, con el servidor.",
    ],
    LanguageHelp => [
        "The language of the tray menu and this window: the system language, or the one picked here. The log and the config file stay in English. Korean, Japanese and Chinese use a font installed on the system.",
        "트레이 메뉴와 이 창의 언어입니다. 시스템 언어를 따르거나 여기서 고른 언어를 씁니다. 로그와 설정 파일은 영어 그대로입니다. 한국어·일본어·중국어는 시스템에 깔린 글꼴을 씁니다.",
        "トレイメニューとこのウィンドウの言語です。システムの言語か、ここで選んだ言語を使います。ログと設定ファイルは英語のままです。日本語・韓国語・中国語はシステムにあるフォントを使います。",
        "托盘菜单和本窗口的语言：跟随系统，或使用此处所选的语言。日志和配置文件保持英文。中文、日文和韩文使用系统中已安装的字体。",
        "系統匣選單和本視窗的語言：跟隨系統，或使用此處所選的語言。記錄檔和設定檔維持英文。中文、日文和韓文使用系統中已安裝的字型。",
        "Die Sprache des Tray-Menüs und dieses Fensters: die Systemsprache oder die hier gewählte. Protokoll und Konfigurationsdatei bleiben englisch. Koreanisch, Japanisch und Chinesisch nutzen eine auf dem System installierte Schrift.",
        "La langue du menu de la barre et de cette fenêtre : celle du système, ou celle choisie ici. Le journal et le fichier de configuration restent en anglais. Le coréen, le japonais et le chinois utilisent une police installée sur le système.",
        "El idioma del menú de la bandeja y de esta ventana: el del sistema o el elegido aquí. El registro y el archivo de configuración quedan en inglés. El coreano, el japonés y el chino usan una fuente instalada en el sistema.",
    ],
    CopyHelp => [
        "Copy the whole log",
        "로그 전체 복사",
        "ログ全体をコピー",
        "复制全部日志",
        "複製全部記錄",
        "Das ganze Protokoll kopieren",
        "Copier tout le journal",
        "Copiar todo el registro",
    ],
    UpstreamHelp => [
        "Your Synergy server (the computer the mouse is plugged into), as HOST:PORT.",
        "Synergy 서버(마우스가 꽂힌 컴퓨터)를 HOST:PORT 형식으로 적습니다.",
        "Synergy サーバー(マウスがつながっているコンピューター)を HOST:PORT 形式で指定します。",
        "Synergy 服务器（连接鼠标的那台电脑），格式为 HOST:PORT。",
        "Synergy 伺服器（接著滑鼠的那台電腦），格式為 HOST:PORT。",
        "Ihr Synergy-Server (der Computer, an dem die Maus hängt), als HOST:PORT.",
        "Votre serveur Synergy (l'ordinateur auquel la souris est branchée), au format HOST:PORT.",
        "Su servidor Synergy (el equipo al que está conectado el ratón), como HOST:PORT.",
    ],
    ListenHelp => [
        "Where the local Synergy client connects, as IP:PORT. Point the client's server address here.",
        "이 컴퓨터의 Synergy 클라이언트가 접속할 주소(IP:PORT)입니다. 클라이언트의 서버 주소를 여기로 지정하세요.",
        "このコンピューターの Synergy クライアントが接続するアドレス(IP:PORT)です。クライアントのサーバーアドレスをここに設定してください。",
        "本机 Synergy 客户端要连接的地址，格式为 IP:PORT。请把客户端的服务器地址设为这里。",
        "本機 Synergy 用戶端要連線的位址，格式為 IP:PORT。請將用戶端的伺服器位址設為這裡。",
        "Wohin sich der lokale Synergy-Client verbindet, als IP:PORT. Tragen Sie diese Adresse im Client als Serveradresse ein.",
        "L'adresse à laquelle le client Synergy local se connecte, au format IP:PORT. Indiquez-la comme adresse du serveur dans le client.",
        "Dónde se conecta el cliente Synergy local, como IP:PORT. Use esta dirección como dirección del servidor en el cliente.",
    ],
    PollingRateHelp => [
        "Most cursor moves per second passed to the client. Of the moves in between only the newest is sent.",
        "클라이언트로 보내는 초당 최대 커서 이동 수입니다. 그사이에 들어온 이동은 가장 최근 것만 보냅니다.",
        "クライアントへ送るカーソル移動の毎秒の上限です。その間に届いた移動は最新のものだけを送ります。",
        "每秒最多向客户端传递的光标移动次数。其间到达的移动只发送最新的一次。",
        "每秒最多傳給用戶端的游標移動次數。其間到達的移動只送出最新的一次。",
        "Höchstzahl der Cursorbewegungen pro Sekunde, die an den Client gehen. Von den Bewegungen dazwischen wird nur die neueste gesendet.",
        "Nombre maximal de déplacements du curseur transmis au client par seconde. Parmi les déplacements intermédiaires, seul le plus récent est envoyé.",
        "Máximo de movimientos del cursor por segundo que se pasan al cliente. De los movimientos intermedios solo se envía el más reciente.",
    ],
    /// `{tick_ms}`, `{verdict_s}`, `{min_drop}`, `{max_drop}`, `{raise}`:
    /// the numbers `adapt` uses.
    AdaptiveHelp => [
        "On Linux it finds the Synergy client and the desktop it feeds by itself; on Windows and macOS it times the client's answers instead. Measures the backlog every {tick_ms} ms while the cursor moves (once a second while it rests) and decides after every {verdict_s} s of cursor motion: a backlog lowers the rate by {min_drop}-{max_drop}%, none raises it by {raise}%. Any whole Hz between min and max can be used.",
        "Linux에서는 Synergy 클라이언트와 그 클라이언트가 입력을 넘기는 데스크톱을 스스로 찾고, Windows와 macOS에서는 클라이언트가 답하는 시간을 잽니다. 커서가 움직이는 동안 {tick_ms} ms마다(멈춰 있으면 1초마다) 밀린 입력을 재고, 커서가 {verdict_s}초 움직일 때마다 판단합니다. 밀림이 있으면 레이트를 {min_drop}-{max_drop}% 낮추고, 없으면 {raise}% 올립니다. 최소와 최대 사이의 정수 Hz는 모두 쓸 수 있습니다.",
        "Linux では Synergy クライアントと、その入力を受け取るデスクトップを自動で見つけ、Windows と macOS ではクライアントの応答時間を測ります。カーソルが動いている間は {tick_ms} ms ごと（止まっている間は 1 秒ごと）に入力の滞留を測り、カーソルが {verdict_s} 秒動くたびに判定します。滞留があればレートを {min_drop}-{max_drop}% 下げ、なければ {raise}% 上げます。最小と最大の間の整数 Hz はどれでも使えます。",
        "在 Linux 上自动找到 Synergy 客户端及其所驱动的桌面，在 Windows 和 macOS 上则测量客户端的应答时间。光标移动时每 {tick_ms} ms 测量一次积压（静止时每秒一次），光标每移动 {verdict_s} 秒判定一次：有积压则把回报率降低 {min_drop}-{max_drop}%，没有则提高 {raise}%。最低与最高之间的任意整数 Hz 都可使用。",
        "在 Linux 上自動找到 Synergy 用戶端及其驅動的桌面，在 Windows 和 macOS 上則測量用戶端的回應時間。游標移動時每 {tick_ms} ms 測量一次積壓（靜止時每秒一次），游標每移動 {verdict_s} 秒判定一次：有積壓就把回報率降低 {min_drop}-{max_drop}%，沒有則提高 {raise}%。最低與最高之間的任何整數 Hz 都可使用。",
        "Unter Linux findet es den Synergy-Client und den Desktop, den er beliefert, selbst; unter Windows und macOS misst es stattdessen, wie schnell der Client antwortet. Misst den Rückstau alle {tick_ms} ms, solange sich der Cursor bewegt (sonst einmal pro Sekunde), und entscheidet nach jeweils {verdict_s} s Cursorbewegung: Ein Rückstau senkt die Rate um {min_drop}-{max_drop} %, keiner hebt sie um {raise} %. Jeder ganze Hz-Wert zwischen Minimum und Maximum ist möglich.",
        "Sous Linux, trouve seul le client Synergy et le bureau qu'il alimente ; sous Windows et macOS, mesure plutôt le temps de réponse du client. Mesure le retard toutes les {tick_ms} ms tant que le curseur bouge (une fois par seconde à l'arrêt) et décide après chaque {verdict_s} s de mouvement du curseur : un retard baisse le taux de {min_drop}-{max_drop} %, aucun le relève de {raise} %. Toute valeur entière en Hz entre le minimum et le maximum est possible.",
        "En Linux encuentra por sí mismo el cliente Synergy y el escritorio al que alimenta; en Windows y macOS mide en su lugar cuánto tarda en responder el cliente. Mide la acumulación cada {tick_ms} ms mientras el cursor se mueve (una vez por segundo en reposo) y decide tras cada {verdict_s} s de movimiento del cursor: una acumulación baja la tasa un {min_drop}-{max_drop} %, ninguna la sube un {raise} %. Se puede usar cualquier valor entero de Hz entre el mínimo y el máximo.",
    ],
    FixedHelp => [
        "Always uses polling_rate.",
        "항상 폴링 레이트 값을 그대로 씁니다.",
        "常にポーリングレートの値をそのまま使います。",
        "始终使用设定的回报率。",
        "始終使用設定的回報率。",
        "Verwendet immer die eingestellte Abfragerate.",
        "Utilise toujours le taux d'interrogation choisi.",
        "Usa siempre la tasa de sondeo elegida.",
    ],
    RangeHelp => [
        "The range adaptive mode moves within, in whole Hz.",
        "adaptive 모드가 레이트를 고르는 범위입니다(정수 Hz).",
        "adaptive モードがレートを選ぶ範囲です(整数 Hz)。",
        "adaptive 模式调整回报率的范围，以整数 Hz 计。",
        "adaptive 模式調整回報率的範圍，以整數 Hz 計。",
        "Der Bereich, in dem der Modus adaptive die Rate wählt, in ganzen Hz.",
        "La plage dans laquelle le mode adaptive choisit le taux, en Hz entiers.",
        "El rango en el que el modo adaptive elige la tasa, en Hz enteros.",
    ],
    SmoothingLabel => [
        "Smooth out network jitter",
        "네트워크 지터 완화",
        "ジッターを平滑化",
        "平滑网络抖动",
        "平滑網路抖動",
        "Netzwerk-Jitter glätten",
        "Lisser la gigue réseau",
        "Suavizar el jitter de red",
    ],
    SmoothingHelp => [
        "Spreads moves the network delivers bunched up evenly over the ticks instead of sending only the newest. Only while moves come bunched is the cursor held back, by up to two ticks (2 ms at 1000 Hz); while they come evenly there is no delay.",
        "네트워크가 몰아서 전달한 이동을 가장 최근 것만 보내지 않고 틱마다 고르게 나눠 보냅니다. 이동이 몰려 올 때만 커서가 최대 두 틱(1000 Hz에서 2 ms) 늦어지고, 고르게 올 때는 지연이 없습니다.",
        "ネットワークがまとめて届けた移動を、最新のものだけ送るのではなくティックごとに均等に分けて送ります。移動がまとまって届くときだけカーソルが最大 2 ティック(1000 Hz で 2 ms)遅れ、均等に届くときは遅延はありません。",
        "把网络成批送达的移动均匀分摊到各个周期发送，而不是只发送最新的一次。只有移动成批到达时光标才会最多延后两个周期（1000 Hz 时为 2 ms）；均匀到达时没有延迟。",
        "把網路成批送達的移動平均分攤到各個週期送出，而不是只送最新的一次。只有移動成批到達時游標才會最多延後兩個週期（1000 Hz 時為 2 ms）；平均到達時沒有延遲。",
        "Verteilt Bewegungen, die das Netzwerk gebündelt liefert, gleichmäßig auf die Takte, statt nur die neueste zu senden. Nur solange Bewegungen gebündelt ankommen, wird der Cursor um bis zu zwei Takte (2 ms bei 1000 Hz) verzögert; kommen sie gleichmäßig, gibt es keine Verzögerung.",
        "Répartit régulièrement sur les cycles les déplacements que le réseau livre par paquets, au lieu de n'envoyer que le plus récent. Le curseur n'est retardé que lorsque les déplacements arrivent groupés, de deux cycles au plus (2 ms à 1000 Hz) ; quand ils arrivent régulièrement, il n'y a aucun retard.",
        "Reparte de forma uniforme entre los ciclos los movimientos que la red entrega agrupados, en lugar de enviar solo el más reciente. Solo mientras los movimientos llegan agrupados se retrasa el cursor, hasta dos ciclos (2 ms a 1000 Hz); cuando llegan de forma uniforme no hay retraso.",
    ],
    ClipboardLabel => [
        "Share the clipboard",
        "클립보드 공유",
        "クリップボードを共有",
        "共享剪贴板",
        "共用剪貼簿",
        "Zwischenablage teilen",
        "Partager le presse-papiers",
        "Compartir el portapapeles",
    ],
    ClipboardHelp => [
        "This computer and the Synergy server share the clipboard both ways: text, HTML and images. The server's size limit applies. The first time, GNOME asks once whether this app may use the clipboard. Files are not shared.",
        "이 PC 와 Synergy 서버가 클립보드를 양방향으로 주고받습니다: 텍스트, HTML, 이미지. 크기 상한은 서버 설정을 따릅니다. 처음 한 번 GNOME 이 클립보드 사용 허락을 묻습니다. 파일은 주고받지 않습니다.",
        "この PC と Synergy サーバーがクリップボードを双方向にやり取りします（テキスト、HTML、画像）。サイズ上限はサーバーの設定に従います。最初の一度だけ、GNOME がクリップボードの使用許可を確認します。ファイルはやり取りしません。",
        "本机与 Synergy 服务器双向共享剪贴板：文本、HTML 和图片。大小上限遵循服务器设置。首次使用时 GNOME 会询问一次是否允许使用剪贴板。不传输文件。",
        "本機與 Synergy 伺服器雙向共用剪貼簿：文字、HTML 和圖片。大小上限依伺服器設定。第一次使用時 GNOME 會詢問一次是否允許使用剪貼簿。不傳輸檔案。",
        "Dieser Rechner und der Synergy-Server teilen die Zwischenablage in beide Richtungen: Text, HTML und Bilder. Es gilt die Größengrenze des Servers. Beim ersten Mal fragt GNOME einmal, ob die App die Zwischenablage nutzen darf. Dateien werden nicht geteilt.",
        "Cet ordinateur et le serveur Synergy partagent le presse-papiers dans les deux sens : texte, HTML et images. La taille maximale du serveur s'applique. La première fois, GNOME demande une seule fois l'autorisation d'utiliser le presse-papiers. Les fichiers ne sont pas partagés.",
        "Este equipo y el servidor Synergy comparten el portapapeles en ambos sentidos: texto, HTML e imágenes. Se aplica el límite de tamaño del servidor. La primera vez, GNOME pregunta una sola vez si la aplicación puede usar el portapapeles. Los archivos no se comparten.",
    ],
    Saved => [
        "Saved - applied by the running relay within a second",
        "저장됨 - 실행 중인 중계기가 1초 안에 반영합니다",
        "保存しました - 実行中のリレーが 1 秒以内に反映します",
        "已保存 - 运行中的中继会在一秒内生效",
        "已儲存 - 執行中的中繼會在一秒內套用",
        "Gespeichert - das laufende Relay übernimmt es innerhalb einer Sekunde",
        "Enregistré - le relais en cours l'applique en moins d'une seconde",
        "Guardado - el retransmisor en ejecución lo aplica en menos de un segundo",
    ],
    /// Names the `Reload` and `Overwrite` buttons.
    ChangedOnDisk => [
        "The config file changed on disk while you were editing. Reload takes its values and drops your edits; Overwrite saves yours over it.",
        "편집하는 동안 설정 파일이 바뀌었습니다. '다시 읽기'는 파일의 값을 가져오고 편집한 내용을 버립니다. '덮어쓰기'는 편집한 내용을 파일에 저장합니다.",
        "編集中に設定ファイルが変更されました。「再読み込み」はファイルの値を読み込み、編集内容を破棄します。「上書き」は編集内容をファイルに保存します。",
        "编辑期间配置文件已在磁盘上被修改。“重新载入”会采用文件中的值并丢弃你的修改；“覆盖”会用你的修改覆盖文件。",
        "編輯期間設定檔已在磁碟上被修改。「重新載入」會採用檔案中的值並捨棄你的修改；「覆寫」會用你的修改覆寫檔案。",
        "Die Konfigurationsdatei wurde während der Bearbeitung geändert. „Neu laden“ übernimmt ihre Werte und verwirft Ihre Änderungen; „Überschreiben“ speichert Ihre Werte darüber.",
        "Le fichier de configuration a changé sur le disque pendant votre modification. « Recharger » reprend ses valeurs et abandonne vos changements ; « Écraser » enregistre les vôtres par-dessus.",
        "El archivo de configuración cambió en el disco mientras lo editaba. «Recargar» toma sus valores y descarta sus cambios; «Sobrescribir» guarda los suyos encima.",
    ],
    Reload => [
        "Reload",
        "다시 읽기",
        "再読み込み",
        "重新载入",
        "重新載入",
        "Neu laden",
        "Recharger",
        "Recargar",
    ],
    Overwrite => [
        "Overwrite",
        "덮어쓰기",
        "上書き",
        "覆盖",
        "覆寫",
        "Überschreiben",
        "Écraser",
        "Sobrescribir",
    ],
    QuitRelay => [
        "Quit synergy-middle",
        "synergy-middle 종료",
        "synergy-middle を終了",
        "退出 synergy-middle",
        "結束 synergy-middle",
        "synergy-middle beenden",
        "Quitter synergy-middle",
        "Salir de synergy-middle",
    ],
    Save => [
        "Save",
        "저장",
        "保存",
        "保存",
        "儲存",
        "Speichern",
        "Enregistrer",
        "Guardar",
    ],
    Close => [
        "Close",
        "닫기",
        "閉じる",
        "关闭",
        "關閉",
        "Schließen",
        "Fermer",
        "Cerrar",
    ],
    /// `{state}`: the relay's state.
    Connection => [
        "Connection: {state}",
        "연결: {state}",
        "接続: {state}",
        "连接：{state}",
        "連線：{state}",
        "Verbindung: {state}",
        "Connexion : {state}",
        "Conexión: {state}",
    ],
    /// `{hz}`: the rate in use.
    CurrentRate => [
        "Current polling rate: {hz} Hz",
        "현재 폴링 레이트: {hz} Hz",
        "現在のポーリングレート: {hz} Hz",
        "当前回报率：{hz} Hz",
        "目前回報率：{hz} Hz",
        "Aktuelle Abfragerate: {hz} Hz",
        "Taux d'interrogation actuel : {hz} Hz",
        "Tasa de sondeo actual: {hz} Hz",
    ],
    /// `{name}`: `Lang::native_name` of the system language.
    LanguageSystem => [
        "System ({name})",
        "시스템 언어 ({name})",
        "システムの言語 ({name})",
        "跟随系统（{name}）",
        "跟隨系統（{name}）",
        "System ({name})",
        "Système ({name})",
        "Sistema ({name})",
    ],
    LogTitle => [
        "Log",
        "로그",
        "ログ",
        "日志",
        "記錄檔",
        "Protokoll",
        "Journal",
        "Registro",
    ],
    Copy => [
        "Copy",
        "복사",
        "コピー",
        "复制",
        "複製",
        "Kopieren",
        "Copier",
        "Copiar",
    ],
    NoLogFile => [
        "No log file: HOME is not set.",
        "로그 파일이 없습니다: HOME이 설정되지 않았습니다.",
        "ログファイルがありません: HOME が設定されていません。",
        "没有日志文件：未设置 HOME。",
        "沒有記錄檔：未設定 HOME。",
        "Keine Protokolldatei: HOME ist nicht gesetzt.",
        "Pas de fichier journal : HOME n'est pas défini.",
        "No hay archivo de registro: HOME no está definido.",
    ],
    NoLogYet => [
        "No log yet. The relay writes it once it runs.",
        "아직 로그가 없습니다. 중계기가 실행되면 기록합니다.",
        "ログはまだありません。リレーが動き出すと書き込みます。",
        "还没有日志。中继运行后会写入。",
        "還沒有記錄。中繼執行後會寫入。",
        "Noch kein Protokoll. Das Relay schreibt es, sobald es läuft.",
        "Pas encore de journal. Le relais l'écrit dès qu'il tourne.",
        "Aún no hay registro. El retransmisor lo escribe en cuanto se ejecuta.",
    ],

    // The info window.

    InfoWindowTitle => [
        "synergy-middle info",
        "synergy-middle 정보",
        "synergy-middle の情報",
        "synergy-middle 信息",
        "synergy-middle 資訊",
        "synergy-middle-Info",
        "Infos sur synergy-middle",
        "Información de synergy-middle",
    ],
    SectionProgram => [
        "Program",
        "프로그램",
        "プログラム",
        "程序",
        "程式",
        "Programm",
        "Programme",
        "Programa",
    ],
    SectionRelay => [
        "Relay",
        "중계기",
        "リレー",
        "中继",
        "中繼",
        "Relay",
        "Relais",
        "Retransmisor",
    ],
    InfoName => [
        "Name",
        "이름",
        "名前",
        "名称",
        "名稱",
        "Name",
        "Nom",
        "Nombre",
    ],
    InfoVersion => [
        "Version",
        "버전",
        "バージョン",
        "版本",
        "版本",
        "Version",
        "Version",
        "Versión",
    ],
    InfoCommit => [
        "Build commit",
        "빌드 커밋",
        "ビルドのコミット",
        "构建提交",
        "建置提交",
        "Build-Commit",
        "Commit du build",
        "Commit de compilación",
    ],
    InfoLicense => [
        "License",
        "라이선스",
        "ライセンス",
        "许可证",
        "授權條款",
        "Lizenz",
        "Licence",
        "Licencia",
    ],
    InfoSource => [
        "Source code",
        "소스 코드",
        "ソースコード",
        "源代码",
        "原始碼",
        "Quellcode",
        "Code source",
        "Código fuente",
    ],
    InfoState => [
        "State",
        "상태",
        "状態",
        "状态",
        "狀態",
        "Zustand",
        "État",
        "Estado",
    ],
    InfoError => [
        "Error",
        "오류",
        "エラー",
        "错误",
        "錯誤",
        "Fehler",
        "Erreur",
        "Error",
    ],
    InfoRate => [
        "Polling rate",
        "폴링 레이트",
        "ポーリングレート",
        "回报率",
        "回報率",
        "Abfragerate",
        "Taux d'interrogation",
        "Tasa de sondeo",
    ],
    InfoListen => [
        "Listen address",
        "수신 주소",
        "待ち受けアドレス",
        "监听地址",
        "監聽位址",
        "Lauschadresse",
        "Adresse d'écoute",
        "Dirección de escucha",
    ],
    InfoUpstream => [
        "Synergy server",
        "Synergy 서버",
        "Synergy サーバー",
        "Synergy 服务器",
        "Synergy 伺服器",
        "Synergy-Server",
        "Serveur Synergy",
        "Servidor Synergy",
    ],
    InfoClients => [
        "Clients",
        "클라이언트",
        "クライアント",
        "客户端",
        "用戶端",
        "Clients",
        "Clients",
        "Clientes",
    ],
    InfoNoClients => [
        "None",
        "없음",
        "なし",
        "无",
        "無",
        "Keine",
        "Aucun",
        "Ninguno",
    ],
    InfoSignal => [
        "Signal",
        "측정 대상",
        "計測対象",
        "监测对象",
        "監測對象",
        "Signal",
        "Signal",
        "Señal",
    ],
    /// `{client}`, `{display}`: process names with their ids; `{channel}`:
    /// libei or X11; `{sockets}`: `InfoOneSocket` or `InfoSockets`.
    InfoSignalSocket => [
        "{client} -> {display} via {channel}, {sockets}",
        "{client} -> {display}, {channel} 경유, {sockets}",
        "{client} -> {display}、{channel} 経由、{sockets}",
        "{client} -> {display}，经由 {channel}，{sockets}",
        "{client} -> {display}，經由 {channel}，{sockets}",
        "{client} -> {display} über {channel}, {sockets}",
        "{client} -> {display} via {channel}, {sockets}",
        "{client} -> {display} vía {channel}, {sockets}",
    ],
    InfoOneSocket => [
        "1 socket",
        "소켓 1개",
        "ソケット 1 個",
        "1 个套接字",
        "1 個通訊端",
        "1 Socket",
        "1 socket",
        "1 socket",
    ],
    /// `{n}`: more than one, or none.
    InfoSockets => [
        "{n} sockets",
        "소켓 {n}개",
        "ソケット {n} 個",
        "{n} 个套接字",
        "{n} 個通訊端",
        "{n} Sockets",
        "{n} sockets",
        "{n} sockets",
    ],
    /// `{why}` stays in English.
    InfoSignalRoundTrip => [
        "round trip to the Synergy client (no display server socket: {why})",
        "Synergy 클라이언트 왕복 시간 (디스플레이 서버 소켓 없음: {why})",
        "Synergy クライアントとの往復時間（ディスプレイサーバーのソケットなし: {why}）",
        "到 Synergy 客户端的往返时间（无显示服务器套接字：{why}）",
        "到 Synergy 用戶端的往返時間（無顯示伺服器通訊端：{why}）",
        "Umlaufzeit zum Synergy-Client (kein Socket des Displayservers: {why})",
        "temps aller-retour vers le client Synergy (aucun socket du serveur d'affichage : {why})",
        "tiempo de ida y vuelta al cliente Synergy (sin socket del servidor gráfico: {why})",
    ],
    InfoClipOff => [
        "Off",
        "꺼짐",
        "オフ",
        "关闭",
        "關閉",
        "Aus",
        "Désactivé",
        "Desactivado",
    ],
    InfoClipOpening => [
        "Opening",
        "여는 중",
        "接続中",
        "正在打开",
        "正在開啟",
        "Wird geöffnet",
        "Ouverture",
        "Abriendo",
    ],
    InfoClipWaiting => [
        "Waiting for permission",
        "허용 기다리는 중",
        "許可待ち",
        "等待授权",
        "等待授權",
        "Wartet auf Erlaubnis",
        "En attente d'autorisation",
        "Esperando permiso",
    ],
    InfoClipReady => [
        "Ready",
        "사용 가능",
        "準備完了",
        "就绪",
        "就緒",
        "Bereit",
        "Prêt",
        "Listo",
    ],
    /// `{why}` stays in English.
    InfoClipReconnecting => [
        "Reconnecting: {why}",
        "다시 연결하는 중: {why}",
        "再接続中: {why}",
        "正在重新连接：{why}",
        "正在重新連線：{why}",
        "Verbindet neu: {why}",
        "Reconnexion : {why}",
        "Reconectando: {why}",
    ],
    /// `{why}` stays in English.
    InfoClipStopped => [
        "Stopped: {why}",
        "멈춤: {why}",
        "停止: {why}",
        "已停止：{why}",
        "已停止：{why}",
        "Angehalten: {why}",
        "Arrêté : {why}",
        "Detenido: {why}",
    ],
    InfoThreadPriority => [
        "Thread priority",
        "스레드 우선순위",
        "スレッド優先度",
        "线程优先级",
        "執行緒優先順序",
        "Thread-Priorität",
        "Priorité des threads",
        "Prioridad de hilos",
    ],
    InfoClientPriority => [
        "Client priority",
        "클라이언트 우선순위",
        "クライアント優先度",
        "客户端优先级",
        "用戶端優先順序",
        "Client-Priorität",
        "Priorité du client",
        "Prioridad del cliente",
    ],
    InfoStarted => [
        "Started",
        "시작 시각",
        "開始時刻",
        "启动时间",
        "啟動時間",
        "Gestartet",
        "Démarré",
        "Iniciado",
    ],
    InfoUptime => [
        "Running for",
        "실행 시간",
        "稼働時間",
        "运行时长",
        "執行時間",
        "Laufzeit",
        "En cours depuis",
        "En ejecución",
    ],
    InfoNotRunning => [
        "synergy-middle is not running.",
        "synergy-middle 이 실행 중이 아닙니다.",
        "synergy-middle は実行されていません。",
        "synergy-middle 未运行。",
        "synergy-middle 未執行。",
        "synergy-middle läuft nicht.",
        "synergy-middle n'est pas lancé.",
        "synergy-middle no se está ejecutando.",
    ],
    InfoUnreadable => [
        "The status of the running relay cannot be read.",
        "실행 중인 중계기의 상태를 읽을 수 없습니다.",
        "実行中のリレーの状態を読み取れません。",
        "无法读取运行中中继的状态。",
        "無法讀取執行中中繼的狀態。",
        "Der Status des laufenden Relays kann nicht gelesen werden.",
        "L'état du relais en cours ne peut pas être lu.",
        "No se puede leer el estado del retransmisor en ejecución.",
    ],
    InfoUpdate => [
        "Latest version",
        "최신 버전",
        "最新バージョン",
        "最新版本",
        "最新版本",
        "Neueste Version",
        "Dernière version",
        "Última versión",
    ],
    /// `{version}`: the newer release.
    InfoUpdateAvailable => [
        "v{version} available",
        "v{version} 있음",
        "v{version} があります",
        "有 v{version} 可用",
        "有 v{version} 可用",
        "v{version} verfügbar",
        "v{version} disponible",
        "v{version} disponible",
    ],
    InfoUpdateUpToDate => [
        "Up to date",
        "최신 상태",
        "最新です",
        "已是最新",
        "已是最新",
        "Aktuell",
        "À jour",
        "Actualizado",
    ],
    InfoUpdateChecking => [
        "Checking...",
        "확인하는 중...",
        "確認中...",
        "正在检查...",
        "正在檢查...",
        "Wird geprüft...",
        "Vérification...",
        "Comprobando...",
    ],
    InfoUpdateInstalling => [
        "Installing v{version}...",
        "v{version} 설치 중...",
        "v{version} をインストール中...",
        "正在安装 v{version}...",
        "正在安裝 v{version}...",
        "v{version} wird installiert...",
        "Installation de v{version}...",
        "Instalando v{version}...",
    ],
    InfoUpdateNotChecked => [
        "Not checked yet",
        "아직 확인 안 함",
        "まだ確認していません",
        "尚未检查",
        "尚未檢查",
        "Noch nicht geprüft",
        "Pas encore vérifié",
        "Aún no comprobado",
    ],
    InfoUpdateOff => [
        "Automatic checks are off",
        "자동 확인 꺼짐",
        "自動確認はオフ",
        "自动检查已关闭",
        "自動檢查已關閉",
        "Automatische Prüfung aus",
        "Vérification automatique désactivée",
        "Comprobación automática desactivada",
    ],
    /// `{why}` stays in English.
    InfoUpdateFailed => [
        "Failed: {why}",
        "실패: {why}",
        "失敗: {why}",
        "失败：{why}",
        "失敗：{why}",
        "Fehlgeschlagen: {why}",
        "Échec : {why}",
        "Error: {why}",
    ],
    InfoCheckUpdates => [
        "Check for updates",
        "업데이트 확인",
        "アップデートを確認",
        "检查更新",
        "檢查更新",
        "Nach Updates suchen",
        "Rechercher des mises à jour",
        "Buscar actualizaciones",
    ],
    InfoInstallUpdate => [
        "Install v{version}",
        "v{version} 설치",
        "v{version} をインストール",
        "安装 v{version}",
        "安裝 v{version}",
        "v{version} installieren",
        "Installer v{version}",
        "Instalar v{version}",
    ],

    // The install and uninstall window, and the lines of what it did
    // (`setup::Done`), which the command line prints in English.

    SetupInstallTitle => [
        "Install synergy-middle",
        "synergy-middle 설치",
        "synergy-middle のインストール",
        "安装 synergy-middle",
        "安裝 synergy-middle",
        "synergy-middle installieren",
        "Installer synergy-middle",
        "Instalar synergy-middle",
    ],
    SetupUninstallTitle => [
        "Uninstall synergy-middle",
        "synergy-middle 제거",
        "synergy-middle のアンインストール",
        "卸载 synergy-middle",
        "解除安裝 synergy-middle",
        "synergy-middle deinstallieren",
        "Désinstaller synergy-middle",
        "Desinstalar synergy-middle",
    ],
    SetupInstallIntro => [
        "Installs synergy-middle for your user and starts it at every login. These are written:",
        "synergy-middle을 이 사용자에게 설치하고 로그인할 때마다 실행되게 합니다. 다음을 씁니다:",
        "synergy-middle をこのユーザーにインストールし、ログインのたびに起動するようにします。次のものを書き込みます:",
        "为当前用户安装 synergy-middle，并在每次登录时启动。将写入以下内容：",
        "為目前使用者安裝 synergy-middle，並在每次登入時啟動。將寫入以下內容：",
        "Installiert synergy-middle für Ihren Benutzer und startet es bei jeder Anmeldung. Geschrieben wird:",
        "Installe synergy-middle pour votre utilisateur et le lance à chaque connexion. Sont écrits :",
        "Instala synergy-middle para su usuario y lo inicia en cada inicio de sesión. Se escribe:",
    ],
    SetupUninstallIntro => [
        "Stops synergy-middle and removes what was installed:",
        "synergy-middle을 멈추고 설치된 것을 지웁니다:",
        "synergy-middle を止め、インストールされたものを削除します:",
        "停止 synergy-middle 并删除已安装的内容：",
        "停止 synergy-middle 並刪除已安裝的內容：",
        "Beendet synergy-middle und entfernt, was installiert wurde:",
        "Arrête synergy-middle et supprime ce qui a été installé :",
        "Detiene synergy-middle y elimina lo que se instaló:",
    ],
    SetupProgram => [
        "Program",
        "프로그램",
        "プログラム",
        "程序",
        "程式",
        "Programm",
        "Programme",
        "Programa",
    ],
    SetupLogin => [
        "Start at login",
        "로그인 시 실행",
        "ログイン時に起動",
        "登录时启动",
        "登入時啟動",
        "Start bei Anmeldung",
        "Lancement à la connexion",
        "Inicio al iniciar sesión",
    ],
    SetupMenu => [
        "Menu entry",
        "메뉴 항목",
        "メニュー項目",
        "菜单项",
        "選單項目",
        "Menüeintrag",
        "Entrée de menu",
        "Entrada de menú",
    ],
    SetupIcon => [
        "Icon",
        "아이콘",
        "アイコン",
        "图标",
        "圖示",
        "Symbol",
        "Icône",
        "Icono",
    ],
    SetupConfig => [
        "Config file",
        "설정 파일",
        "設定ファイル",
        "配置文件",
        "設定檔",
        "Konfigurationsdatei",
        "Fichier de configuration",
        "Archivo de configuración",
    ],
    SetupService => [
        "systemd user service",
        "systemd 사용자 서비스",
        "systemd ユーザーサービス",
        "systemd 用户服务",
        "systemd 使用者服務",
        "systemd-Benutzerdienst",
        "Service utilisateur systemd",
        "Servicio de usuario de systemd",
    ],
    SetupState => [
        "Logs and state",
        "로그와 상태",
        "ログと状態",
        "日志和状态",
        "記錄與狀態",
        "Protokolle und Zustand",
        "Journaux et état",
        "Registros y estado",
    ],
    /// After the config file's path on install.
    SetupCreatedIfMissing => [
        "(created only if it does not exist)",
        "(없을 때만 만듦)",
        "(ない場合のみ作成)",
        "（仅在不存在时创建）",
        "（僅在不存在時建立）",
        "(nur angelegt, wenn sie fehlt)",
        "(créé seulement s'il n'existe pas)",
        "(solo se crea si no existe)",
    ],
    /// After the config file's path on uninstall without purge.
    SetupKept => [
        "(kept)",
        "(남겨 둠)",
        "(残します)",
        "（保留）",
        "（保留）",
        "(bleibt erhalten)",
        "(conservé)",
        "(se conserva)",
    ],
    SetupPurge => [
        "Also delete the config file",
        "설정 파일도 지우기",
        "設定ファイルも削除する",
        "同时删除配置文件",
        "同時刪除設定檔",
        "Auch die Konfigurationsdatei löschen",
        "Supprimer aussi le fichier de configuration",
        "Eliminar también el archivo de configuración",
    ],
    SetupRestartNote => [
        "When this window closes, synergy-middle restarts from the installed program.",
        "이 창을 닫으면 synergy-middle이 설치된 프로그램으로 다시 시작합니다.",
        "このウィンドウを閉じると、synergy-middle はインストールしたプログラムで再起動します。",
        "关闭此窗口后，synergy-middle 将从已安装的程序重新启动。",
        "關閉此視窗後，synergy-middle 會從已安裝的程式重新啟動。",
        "Wenn dieses Fenster geschlossen wird, startet synergy-middle aus dem installierten Programm neu.",
        "À la fermeture de cette fenêtre, synergy-middle redémarre depuis le programme installé.",
        "Al cerrar esta ventana, synergy-middle se reinicia desde el programa instalado.",
    ],
    SetupQuitNote => [
        "When this window closes, synergy-middle quits.",
        "이 창을 닫으면 synergy-middle이 종료됩니다.",
        "このウィンドウを閉じると、synergy-middle は終了します。",
        "关闭此窗口后，synergy-middle 将退出。",
        "關閉此視窗後，synergy-middle 會結束。",
        "Wenn dieses Fenster geschlossen wird, beendet sich synergy-middle.",
        "À la fermeture de cette fenêtre, synergy-middle se ferme.",
        "Al cerrar esta ventana, synergy-middle se cierra.",
    ],
    SetupInstallButton => [
        "Install",
        "설치",
        "インストール",
        "安装",
        "安裝",
        "Installieren",
        "Installer",
        "Instalar",
    ],
    SetupUninstallButton => [
        "Uninstall",
        "제거",
        "アンインストール",
        "卸载",
        "解除安裝",
        "Deinstallieren",
        "Désinstaller",
        "Desinstalar",
    ],
    /// `{paths}`: the folders, comma separated.
    SetupNeedsAdmin => [
        "Cannot write in {paths}. Run it as administrator to go on.",
        "{paths}에 쓸 수 없습니다. 계속하려면 관리자 권한으로 실행하세요.",
        "{paths} に書き込めません。続けるには管理者として実行してください。",
        "无法写入 {paths}。要继续，请以管理员身份运行。",
        "無法寫入 {paths}。若要繼續，請以系統管理員身分執行。",
        "In {paths} kann nicht geschrieben werden. Zum Fortfahren als Administrator ausführen.",
        "Impossible d'écrire dans {paths}. Lancez-le en tant qu'administrateur pour continuer.",
        "No se puede escribir en {paths}. Ejecútelo como administrador para continuar.",
    ],
    SetupRunAsAdmin => [
        "Run as administrator",
        "관리자 권한으로 실행",
        "管理者として実行",
        "以管理员身份运行",
        "以系統管理員身分執行",
        "Als Administrator ausführen",
        "Exécuter en tant qu'administrateur",
        "Ejecutar como administrador",
    ],
    SetupWorking => [
        "Working...",
        "진행 중...",
        "処理中...",
        "正在处理...",
        "正在處理...",
        "Wird ausgeführt...",
        "En cours...",
        "En curso...",
    ],
    SetupInstalled => [
        "Installed.",
        "설치했습니다.",
        "インストールしました。",
        "已安装。",
        "已安裝。",
        "Installiert.",
        "Installé.",
        "Instalado.",
    ],
    SetupUninstalled => [
        "Uninstalled.",
        "제거했습니다.",
        "アンインストールしました。",
        "已卸载。",
        "已解除安裝。",
        "Deinstalliert.",
        "Désinstallé.",
        "Desinstalado.",
    ],
    /// `{error}` stays in English.
    SetupFailed => [
        "Failed: {error}",
        "실패: {error}",
        "失敗: {error}",
        "失败：{error}",
        "失敗：{error}",
        "Fehlgeschlagen: {error}",
        "Échec : {error}",
        "Error: {error}",
    ],
    SetupAdminExit => [
        "The run as administrator ended with exit code {code}.",
        "관리자 권한 실행이 종료 코드 {code}(으)로 끝났습니다.",
        "管理者としての実行は終了コード {code} で終わりました。",
        "以管理员身份运行已结束，退出码为 {code}。",
        "以系統管理員身分執行已結束，結束代碼為 {code}。",
        "Die Ausführung als Administrator endete mit Code {code}.",
        "L'exécution en tant qu'administrateur s'est terminée avec le code {code}.",
        "La ejecución como administrador terminó con el código {code}.",
    ],
    DoneInstalled => [
        "installed {path}",
        "설치함: {path}",
        "インストールしました: {path}",
        "已安装：{path}",
        "已安裝：{path}",
        "installiert: {path}",
        "installé : {path}",
        "instalado: {path}",
    ],
    DoneInPlace => [
        "{path} is this program; left as it is",
        "그대로 둠 (지금 실행 중인 이 프로그램): {path}",
        "そのままにしました (実行中のこのプログラム): {path}",
        "保持不变（就是正在运行的此程序）：{path}",
        "保持不變（就是正在執行的此程式）：{path}",
        "{path} ist dieses Programm und bleibt, wie es ist",
        "{path} est ce programme ; laissé tel quel",
        "{path} es este programa; se deja como está",
    ],
    DoneCreated => [
        "created {path}",
        "만듦: {path}",
        "作成しました: {path}",
        "已创建：{path}",
        "已建立：{path}",
        "angelegt: {path}",
        "créé : {path}",
        "creado: {path}",
    ],
    DoneKeptExisting => [
        "kept existing {path}",
        "있던 파일 그대로 씀: {path}",
        "既存のものをそのまま使います: {path}",
        "保留现有文件：{path}",
        "保留現有檔案：{path}",
        "vorhandene Datei behalten: {path}",
        "fichier existant conservé : {path}",
        "se conserva el archivo existente: {path}",
    ],
    DoneKept => [
        "kept {path}",
        "남겨 둠: {path}",
        "残しました: {path}",
        "已保留：{path}",
        "已保留：{path}",
        "behalten: {path}",
        "conservé : {path}",
        "conservado: {path}",
    ],
    DoneRemoved => [
        "removed {path}",
        "지움: {path}",
        "削除しました: {path}",
        "已删除：{path}",
        "已刪除：{path}",
        "entfernt: {path}",
        "supprimé : {path}",
        "eliminado: {path}",
    ],
    /// `{why}` stays in English.
    DoneNotRemoved => [
        "could not remove {path}: {why}",
        "지우지 못함: {path}: {why}",
        "削除できませんでした: {path}: {why}",
        "无法删除：{path}：{why}",
        "無法刪除：{path}：{why}",
        "konnte nicht entfernt werden: {path}: {why}",
        "suppression impossible : {path} : {why}",
        "no se pudo eliminar: {path}: {why}",
    ],
    DoneStateRemoved => [
        "removed the logs and state in {path}",
        "로그와 상태를 지움: {path}",
        "ログと状態を削除しました: {path}",
        "已删除日志和状态：{path}",
        "已刪除記錄與狀態：{path}",
        "Protokolle und Zustand entfernt: {path}",
        "journaux et état supprimés : {path}",
        "registros y estado eliminados: {path}",
    ],
    DoneStopped => [
        "stopped synergy-middle (process {pid})",
        "synergy-middle 멈춤 (프로세스 {pid})",
        "synergy-middle を停止しました (プロセス {pid})",
        "已停止 synergy-middle（进程 {pid}）",
        "已停止 synergy-middle（處理程序 {pid}）",
        "synergy-middle beendet (Prozess {pid})",
        "synergy-middle arrêté (processus {pid})",
        "synergy-middle detenido (proceso {pid})",
    ],
    DoneLoginOn => [
        "starts at login ({what})",
        "로그인 시 실행 ({what})",
        "ログイン時に起動します ({what})",
        "登录时启动（{what}）",
        "登入時啟動（{what}）",
        "startet bei der Anmeldung ({what})",
        "se lance à la connexion ({what})",
        "se inicia al iniciar sesión ({what})",
    ],
    DoneLoginOff => [
        "no longer starts at login ({what})",
        "로그인 시 실행 안 함 ({what})",
        "ログイン時に起動しなくなりました ({what})",
        "登录时不再启动（{what}）",
        "登入時不再啟動（{what}）",
        "startet nicht mehr bei der Anmeldung ({what})",
        "ne se lance plus à la connexion ({what})",
        "ya no se inicia al iniciar sesión ({what})",
    ],
    DoneServiceRunning => [
        "the systemd user service still runs; it was not stopped. Stop it with: systemctl --user stop synergy-middle",
        "systemd 사용자 서비스는 아직 실행 중이며 멈추지 않았습니다. 멈추려면: systemctl --user stop synergy-middle",
        "systemd ユーザーサービスはまだ動いています (停止していません)。停止するには: systemctl --user stop synergy-middle",
        "systemd 用户服务仍在运行，未被停止。停止方法：systemctl --user stop synergy-middle",
        "systemd 使用者服務仍在執行，未被停止。停止方法：systemctl --user stop synergy-middle",
        "der systemd-Benutzerdienst läuft noch und wurde nicht beendet. Beenden mit: systemctl --user stop synergy-middle",
        "le service utilisateur systemd tourne encore ; il n'a pas été arrêté. Pour l'arrêter : systemctl --user stop synergy-middle",
        "el servicio de usuario de systemd sigue en marcha; no se detuvo. Para detenerlo: systemctl --user stop synergy-middle",
    ],
    DoneMovedAside => [
        "moved {path} to {to}; Windows deletes it at the next restart",
        "{to}(으)로 옮김: {path}. 다음 재시작 때 Windows가 지웁니다",
        "{to} に移動しました: {path}。次回の再起動時に Windows が削除します",
        "已移到 {to}：{path}。Windows 会在下次重启时删除它",
        "已移到 {to}：{path}。Windows 會在下次重新啟動時刪除它",
        "{path} nach {to} verschoben; Windows löscht es beim nächsten Neustart",
        "{path} déplacé vers {to} ; Windows le supprime au prochain redémarrage",
        "{path} movido a {to}; Windows lo elimina en el próximo reinicio",
    ],
    DoneMovedAsideLeft => [
        "moved {path} to {to}; the next install or uninstall deletes it",
        "{to}(으)로 옮김: {path}. 다음 설치나 제거 때 지웁니다",
        "{to} に移動しました: {path}。次回のインストールまたはアンインストール時に削除します",
        "已移到 {to}：{path}。下次安装或卸载时会删除它",
        "已移到 {to}：{path}。下次安裝或解除安裝時會刪除它",
        "{path} nach {to} verschoben; die nächste Installation oder Deinstallation löscht es",
        "{path} déplacé vers {to} ; la prochaine installation ou désinstallation le supprime",
        "{path} movido a {to}; la próxima instalación o desinstalación lo elimina",
    ],
    DoneLaunched => [
        "started synergy-middle",
        "synergy-middle 시작함",
        "synergy-middle を起動しました",
        "已启动 synergy-middle",
        "已啟動 synergy-middle",
        "synergy-middle gestartet",
        "synergy-middle lancé",
        "synergy-middle iniciado",
    ],
    /// `{why}` stays in English.
    DoneNotLaunched => [
        "not started now ({why}); it starts at the next login",
        "지금은 시작하지 않음 ({why}). 다음 로그인 때 시작합니다",
        "今は起動しません ({why})。次回のログイン時に起動します",
        "现在未启动（{why}），将在下次登录时启动",
        "現在未啟動（{why}），將在下次登入時啟動",
        "jetzt nicht gestartet ({why}); Start bei der nächsten Anmeldung",
        "pas lancé maintenant ({why}) ; il démarre à la prochaine connexion",
        "no se inició ahora ({why}); se inicia en el próximo inicio de sesión",
    ],
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_language_from_locale_variables() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |var: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == var)
                    .map(|(_, v)| v.to_string())
            }
        };
        for (vars, want) in [
            (&[("LANG", "ko_KR.UTF-8")][..], Lang::Ko),
            (&[("LANG", "ja_JP.eucJP")], Lang::Ja),
            (&[("LANG", "zh_CN.UTF-8")], Lang::ZhCn),
            (&[("LANG", "zh_SG")], Lang::ZhCn),
            (&[("LANG", "zh_TW.UTF-8")], Lang::ZhTw),
            (&[("LANG", "zh_HK.UTF-8")], Lang::ZhTw),
            (&[("LANG", "zh")], Lang::ZhCn),
            (&[("LANG", "de_AT.UTF-8")], Lang::De),
            (&[("LANG", "fr_FR@euro")], Lang::Fr),
            (&[("LANG", "es_MX.UTF-8")], Lang::Es),
            (&[("LANG", "en_GB.UTF-8")], Lang::En),
            (&[("LANG", "pt_BR.UTF-8")], Lang::En),
            (&[("LANG", "C")], Lang::En),
            (&[("LANG", "C.UTF-8")], Lang::En),
            (&[("LANG", "POSIX")], Lang::En),
            (&[], Lang::En),
            (
                &[("LANG", "ko_KR.UTF-8"), ("LC_MESSAGES", "de_DE.UTF-8")],
                Lang::De,
            ),
            (
                &[
                    ("LANG", "ko_KR.UTF-8"),
                    ("LC_MESSAGES", "de_DE.UTF-8"),
                    ("LC_ALL", "ja_JP.UTF-8"),
                ],
                Lang::Ja,
            ),
            (&[("LANG", "ko_KR.UTF-8"), ("LC_ALL", "")], Lang::Ko),
            (&[("LANG", "ko_KR.UTF-8"), ("LC_ALL", "C")], Lang::Ko),
            (
                &[("LANG", "fr_FR.UTF-8"), ("LC_MESSAGES", "POSIX")],
                Lang::Fr,
            ),
            (
                &[("LANG", "ko_KR.UTF-8"), ("LC_ALL", "pt_PT.UTF-8")],
                Lang::En,
            ),
        ] {
            assert_eq!(from_env(env(vars)), want, "{vars:?}");
        }
        assert_eq!(env_locale(env(&[])), None);
        assert_eq!(env_locale(env(&[("LANG", "C.UTF-8")])), None);
        assert_eq!(
            env_locale(env(&[("LANG", "ko_KR.UTF-8"), ("LC_ALL", "C")])),
            Some("ko_KR.UTF-8".to_string())
        );
    }

    #[test]
    fn macos_preferred_language_names() {
        for (name, want) in [
            ("ko-KR", Lang::Ko),
            ("ja-JP", Lang::Ja),
            ("zh-Hans-CN", Lang::ZhCn),
            ("zh-Hant-TW", Lang::ZhTw),
            ("zh-Hant-HK", Lang::ZhTw),
            ("de-DE", Lang::De),
            ("en-US", Lang::En),
            ("fr", Lang::Fr),
        ] {
            assert_eq!(from_locale(name), want, "{name}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_has_a_preferred_language() {
        let lang = macos::preferred_language().expect("a preferred language");
        assert!(!lang.is_empty() && lang.is_ascii(), "{lang}");
    }

    #[test]
    fn windows_language_ids() {
        for (id, want) in [
            (0x0409, Lang::En),
            (0x0809, Lang::En),
            (0x0412, Lang::Ko),
            (0x0411, Lang::Ja),
            (0x0804, Lang::ZhCn),
            (0x1004, Lang::ZhCn),
            (0x0404, Lang::ZhTw),
            (0x0c04, Lang::ZhTw),
            (0x1404, Lang::ZhTw),
            (0x0407, Lang::De),
            (0x0c07, Lang::De),
            (0x040c, Lang::Fr),
            (0x0c0a, Lang::Es),
            (0x0416, Lang::En),
        ] {
            assert_eq!(from_langid(id), want, "{id:#06x}");
        }
    }

    #[test]
    fn choices_parse_exactly() {
        assert_eq!(parse_choice("language", "auto"), Ok(Choice::Auto));
        for l in Lang::ALL {
            assert_eq!(parse_choice("language", l.code()), Ok(Choice::Lang(l)));
            assert_eq!(Choice::Lang(l).as_str(), l.code());
        }
        assert_eq!(
            parse_choice("language", "zh-TW"),
            Ok(Choice::Lang(Lang::ZhTw))
        );
        for bad in [
            "", "Auto", "EN", "kr", "zh", "zh_CN", "zh-cn", "pt", "ko_KR",
        ] {
            assert_eq!(
                parse_choice("--language", bad),
                Err(format!(
                    "--language must be one of auto, en, ko, ja, zh-CN, zh-TW, de, fr, es, got {bad}"
                ))
            );
        }
        assert_eq!(Choice::Lang(Lang::Fr).resolve(), Lang::Fr);
    }

    #[test]
    fn every_text_has_every_language() {
        for &key in Key::ALL {
            let en = key.text(Lang::En);
            let places: Vec<&str> = en.match_indices('{').map(|(i, _)| &en[i..]).collect();
            for lang in Lang::ALL {
                let text = key.text(lang);
                assert!(!text.trim().is_empty(), "{key:?} {lang:?}");
                assert!(
                    !text.contains('\u{2014}'),
                    "{key:?} {lang:?} has an em dash"
                );
                for place in &places {
                    let name = &place[..=place.find('}').unwrap()];
                    assert!(text.contains(name), "{key:?} {lang:?} lacks {name}");
                }
            }
        }
        assert_ne!(Key::Save.text(Lang::Ko), Key::Save.text(Lang::En));
        assert_eq!(Key::StateConnected.text(Lang::ZhTw), "已連線");
    }

    #[test]
    fn fill_puts_values_in_places() {
        assert_eq!(
            fill(
                Key::AdaptiveHelp.text(Lang::Ko),
                &[
                    ("tick_ms", &4),
                    ("verdict_s", &0.5),
                    ("min_drop", &5),
                    ("max_drop", &30),
                    ("raise", &10)
                ]
            ),
            "Linux에서는 Synergy 클라이언트와 그 클라이언트가 입력을 넘기는 데스크톱을 스스로 찾고, \
             Windows와 macOS에서는 클라이언트가 답하는 시간을 잽니다. 커서가 움직이는 동안 4 ms마다(멈춰 있으면 1초마다) 밀린 입력을 재고, 커서가 0.5초 움직일 때마다 판단합니다. 밀림이 있으면 레이트를 \
             5-30% 낮추고, 없으면 10% 올립니다. 최소와 최대 사이의 정수 Hz는 모두 쓸 수 있습니다."
        );
        assert_eq!(fill("{a} {b} {a}", &[("a", &1), ("b", &"x")]), "1 x 1");
    }

    #[test]
    fn the_global_language_follows_set() {
        set(Lang::Ja);
        assert_eq!(current(), Lang::Ja);
        assert_eq!(tr(Key::MenuQuit), "終了");
        set(Lang::En);
        assert_eq!(tr(Key::MenuQuit), "Quit");
    }

    #[test]
    fn native_names_and_codes_are_distinct() {
        let mut codes: Vec<_> = Lang::ALL.iter().map(|l| l.code()).collect();
        codes.sort();
        codes.dedup();
        assert_eq!(codes.len(), 8);
        assert_eq!(Lang::ZhCn.native_name(), "简体中文");
        assert!(Lang::Ko.needs_cjk_font() && !Lang::De.needs_cjk_font());
        assert_eq!(choices_list(), "auto, en, ko, ja, zh-CN, zh-TW, de, fr, es");
    }
}
