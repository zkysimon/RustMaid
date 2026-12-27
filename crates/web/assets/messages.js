// Match the original msg/detail exactly. Most replies already use English.
const messages = new Map();
function add(en, cn, tw, ja, source = en) {
  messages.set(source, {en, "zh-cn": cn, "zh-tw": tw, ja});
}

// Console access and sessions
add("Sign-in failed. Check your Web secret key.",
  "登录失败，请检查网页访问密钥。", "登入失敗，請檢查網頁存取密鑰。", "ログインできません。Web シークレットキーを確認してください。",
  "登录失败，请检查输入的密钥");
add("Your session is invalid or has expired. Sign in again.",
  "会话无效或已过期，请重新登录。", "工作階段無效或已過期，請重新登入。", "セッションが無効か、有効期限が切れています。もう一度ログインしてください。",
  "登录验证失败或已失效，请重新登录");
add("Set a non-default WEB_SECRET_KEY to listen on a non-loopback address.",
  "监听非回环地址时，必须设置非默认的 WEB_SECRET_KEY。",
  "監聽非回送位址時，必須將 WEB_SECRET_KEY 設為非預設值。",
  "ループバック以外のアドレスで待ち受けるには、WEB_SECRET_KEY を既定値から変更してください。",
  "监听非回环地址时，必须设置非默认的 WEB_SECRET_KEY");
add("Forwarding requires a private console key",
  "转发请求需要专用的网页访问密钥。", "轉送請求需要專用的網頁存取密鑰。", "リクエストの転送には管理画面専用のシークレットキーが必要です。");
add("Loopback host required",
  "请通过回环地址访问。", "請透過回送位址存取。", "ループバックアドレスからアクセスしてください。");
add("Origin not allowed",
  "请求来源未获授权。", "請求來源未獲授權。", "このオリジンからのリクエストは許可されていません。");
add("System clock unavailable",
  "无法读取系统时间。", "無法讀取系統時間。", "システム時刻を取得できません。");
add("Could not issue session",
  "无法创建登录会话。", "無法建立登入工作階段。", "ログインセッションを作成できません。");

// Telegram sign-in
add("Signed in", "登录成功", "登入成功", "ログインしました", "登录成功");
add("Already signed in", "已登录", "已登入", "ログイン済みです", "已登录");
add("This sign-in expired. Choose a login method to start again.",
  "本次登录已失效，请重新选择登录方式。", "本次登入已失效，請重新選擇登入方式。", "ログインの有効期限が切れました。ログイン方法を選び直してください。");
add("Scan the QR code with Telegram.",
  "请用 Telegram 扫描二维码。", "請用 Telegram 掃描 QR 碼。", "Telegram で QR コードをスキャンしてください。", "未扫码");
add("Code sent", "验证码已发送。", "驗證碼已傳送。", "認証コードを送信しました。");
add("Enter your Telegram two-step verification password.",
  "请输入 Telegram 两步验证密码。", "請輸入 Telegram 兩步驗證密碼。", "Telegram の二段階認証パスワードを入力してください。", "需要密码");
add("Incorrect password. Try again.",
  "密码错误，请重试。", "密碼錯誤，請重試。", "パスワードが違います。もう一度入力してください。", "密码错误");
add("Sign-in expired. Scan the QR code again.",
  "登录已过期，请重新扫码。", "登入已逾時，請重新掃描 QR 碼。", "ログインの有効期限が切れました。QR コードをもう一度スキャンしてください。",
  "登录状态过期，请重新扫码登录");
add("Telegram sign-in failed. Check the current login step and try again.",
  "Telegram 登录失败，请确认当前登录步骤后重试。",
  "Telegram 登入失敗，請確認目前的登入步驟後重試。",
  "Telegram にログインできません。現在のログイン手順を確認して、もう一度お試しください。");

// Passkey requests and verification
add("Passkey sign-in expired. Request new sign-in options.",
  "通行密钥登录已过期，请重新获取登录参数。", "通行密鑰登入已逾時，請重新取得登入參數。",
  "パスキーでのログインの有効期限が切れました。ログイン情報を再取得してください。",
  "通行密钥登录已过期，请重新获取登录参数");
add("Telegram returned invalid passkey request options",
  "Telegram 返回的通行密钥登录参数无效。", "Telegram 傳回的通行密鑰登入參數無效。", "Telegram から受け取ったパスキーの認証パラメーターが無効です。");
add("Invalid passkey assertion",
  "通行密钥验证数据无效。", "通行密鑰驗證資料無效。", "パスキーの認証データが無効です。");
add("Telegram passkey sign-in requires a user handle from your device.",
  "使用通行密钥登录 Telegram 时，设备必须提供用户标识。",
  "使用通行密鑰登入 Telegram 時，裝置必須提供使用者識別碼。",
  "Telegram にパスキーでログインするには、端末からユーザー識別子を取得する必要があります。");
add("Telegram requested a different data center. Use QR or phone sign-in.",
  "Telegram 要求切换数据中心，请改用扫码或手机号登录。",
  "Telegram 要求切換資料中心，請改用 QR 碼或手機號碼登入。",
  "Telegram が別のデータセンターを指定しました。QR コードまたは電話番号でログインしてください。");
add("Telegram rejected this passkey origin. Use QR or phone sign-in.",
  "Telegram 不允许在此网站使用通行密钥，请改用扫码或手机号登录。",
  "Telegram 不允許在此網站使用通行密鑰，請改用 QR 碼或手機號碼登入。",
  "このサイトでは Telegram のパスキーを使えません。QR コードまたは電話番号でログインしてください。");
add("Telegram could not complete passkey sign-in. Request new options and try again.",
  "Telegram 通行密钥登录失败，请重新获取登录参数后重试。",
  "Telegram 通行密鑰登入失敗，請重新取得登入參數後重試。",
  "パスキーで Telegram にログインできません。ログイン情報を再取得して、もう一度お試しください。");

// Passkey sign-in can also expose account and session checks.
add("Create the Telegram account in an official client before signing in",
  "请先在 Telegram 官方客户端注册账号，再登录。", "請先在 Telegram 官方用戶端註冊帳號，再登入。",
  "Telegram の公式アプリでアカウントを作成してからログインしてください。");
add("Telegram did not return one account identity",
  "无法确定唯一的 Telegram 账号。", "無法確認唯一的 Telegram 帳號。", "Telegram アカウントを一つに特定できませんでした。");
add("Telegram did not return the current account identity",
  "Telegram 未返回当前账号信息。", "Telegram 未傳回目前的帳號資訊。", "Telegram から現在のアカウント情報を取得できませんでした。");
add("Telegram returned a different account than the saved session owner",
  "Telegram 返回的账号与已保存的会话不符。", "Telegram 傳回的帳號與已儲存的工作階段不符。",
  "Telegram アカウントが保存済みのセッションと一致しません。");
add("Telegram returned a different account than the session owner",
  "Telegram 返回的账号与当前会话不符。", "Telegram 傳回的帳號與目前的工作階段不符。",
  "Telegram アカウントが現在のセッションと一致しません。");
add("The saved Telegram session owner has changed",
  "已保存的 Telegram 会话所属账号已变更。", "已儲存的 Telegram 工作階段所屬帳號已變更。", "保存済みの Telegram セッションの所有者が変わりました。");
add("The Telegram update receiver has already been taken",
  "Telegram 消息更新接收器已被占用。", "Telegram 訊息更新接收器已被占用。", "Telegram の更新受信処理はすでに使用中です。");
add("This is not a grammers SQLite session. Select a separate session path for a new login",
  "现有文件不是 grammers SQLite 会话文件，请选择其他会话路径重新登录。",
  "現有檔案不是 grammers SQLite 工作階段檔案，請選擇其他工作階段路徑重新登入。",
  "既存のファイルは grammers の SQLite セッションではありません。別のセッションパスを指定してログインしてください。");

// Management API and plugins
add("Success", "操作成功", "操作成功", "処理が完了しました");
messages.set("ok", messages.get("Success"));
add("Invalid JSON request", "JSON 请求无效。", "JSON 請求無效。", "JSON リクエストが無効です。");
add("Unsupported language", "不支持所选语言。", "不支援所選語言。", "選択した言語には対応していません。");
add("Invalid status", "状态值无效。", "狀態值無效。", "ステータスの値が無効です。");
add("Invalid group ID", "群组 ID 无效。", "群組 ID 無效。", "グループ ID が無効です。");
add("This operation is unavailable in this runtime",
  "当前运行环境不支持此操作。", "目前的執行環境不支援此操作。", "現在の実行環境ではこの操作を利用できません。");
add("Application service unavailable",
  "应用服务不可用。", "應用程式服務無法使用。", "アプリケーションサービスを利用できません。");
add("The application could not apply this change",
  "无法应用此更改。", "無法套用這項變更。", "変更を適用できませんでした。");
add("Local plugin is not installed", "本地未安装此插件。", "本機尚未安裝此外掛。", "このプラグインはローカルにインストールされていません。");
add("Invalid plugin name", "插件名称无效。", "外掛名稱無效。", "プラグイン名が無効です。");
add("Plugin not found", "找不到插件。", "找不到外掛。", "プラグインが見つかりません。");
add("Unable to search the plugin catalog",
  "无法搜索插件目录。", "無法搜尋外掛目錄。", "プラグインカタログを検索できません。");
add("Choose either a value or unset",
  "不能同时设置新值和删除配置。", "無法同時指定新值和刪除設定。", "値の指定と設定の削除は同時にできません。");
add("Cannot access this setting. Check the key, plugin permissions and storage limits.",
  "无法访问此配置，请检查配置键、插件权限和存储空间限制。",
  "無法存取此設定，請檢查設定鍵、外掛權限和儲存空間限制。",
  "この設定にアクセスできません。設定キー、プラグインの権限、ストレージの上限を確認してください。");

// Public update errors
add("Set a Web secret key to authorize RustMaid updates",
  "请先设置网页访问密钥，再更新 RustMaid。", "請先設定網頁存取密鑰，再更新 RustMaid。", "RustMaid をアップデートするには Web シークレットキーを設定してください。");
add("Self-update requires the unpacked official RustMaid release. Update a source build with its build procedure.",
  "只有解压后的 RustMaid 官方发行版支持内置更新。从源码构建的版本请按原构建流程更新。",
  "只有解壓縮後的 RustMaid 官方發行版支援內建更新。從原始碼建置的版本請依原建置流程更新。",
  "内蔵のアップデート機能には展開済みの RustMaid 公式リリースが必要です。ソースからビルドした場合は、元のビルド手順で更新してください。");
add("RustMaid needs write access to its release installation. Check the service account and read-only mounts.",
  "RustMaid 需要安装目录的写入权限，请检查服务账号权限和只读挂载。",
  "RustMaid 需要安裝目錄的寫入權限，請檢查服務帳號權限和唯讀掛載。",
  "RustMaid のインストール先に書き込めません。サービスアカウントの権限と読み取り専用マウントを確認してください。");
add("The RustMaid installation or update directory has unsafe ownership, permissions or links.",
  "RustMaid 安装目录或更新目录的所有者、权限或链接存在安全风险。",
  "RustMaid 安裝目錄或更新目錄的擁有者、權限或連結存在安全風險。",
  "RustMaid のインストール先または更新用ディレクトリの所有者、権限、リンクのいずれかに安全上の問題があります。");
add("Install the complete RustMaid release with its paired Python worker; remove any external legacy-host override before updating.",
  "请安装包含配套 Python 工作进程的完整 RustMaid 发行版，并在更新前移除指向外部程序的 legacy-host 配置。",
  "請安裝含配套 Python 工作處理序的完整 RustMaid 發行版，並在更新前移除指向外部程式的 legacy-host 設定。",
  "付属の Python ワーカーを含む RustMaid リリース全体をインストールし、更新前に外部の legacy-host を指定する設定を解除してください。");
add("The selected release's Python plugin dependencies could not be verified.",
  "无法验证所选版本的 Python 插件依赖。", "無法驗證所選版本的 Python 外掛相依套件。", "選択したバージョンの Python プラグインの依存関係を確認できませんでした。");
add("This image does not opt in to release updates. Use the official RustMaid image with the existing instance volume, or update your custom image on its host.",
  "此镜像未启用版本更新。请使用 RustMaid 官方镜像并挂载现有实例卷，或在宿主机上更新自定义镜像。",
  "此映像檔未啟用版本更新。請使用 RustMaid 官方映像檔並掛載現有的執行個體磁碟區，或在主機上更新自訂映像檔。",
  "このイメージではリリース更新が無効です。既存のインスタンスのボリュームを RustMaid 公式イメージで使うか、ホスト側でカスタムイメージを更新してください。");
add("Another RustMaid update is in progress.",
  "RustMaid 正在更新，请稍后再试。", "RustMaid 正在更新，請稍後再試。", "RustMaid はすでにアップデート中です。");
add("RustMaid updates require the running account service or the local update command.",
  "请先启动账号服务，或在本地运行更新命令来更新 RustMaid。",
  "請先啟動帳號服務，或在本機執行更新指令來更新 RustMaid。",
  "RustMaid をアップデートするには、アカウントサービスを起動するか、ローカルで更新コマンドを実行してください。");
add("RustMaid could not apply the release update. Check the service log.",
  "RustMaid 更新失败，请查看服务日志。", "RustMaid 更新失敗，請查看服務記錄。", "RustMaid のアップデートに失敗しました。サービスログを確認してください。");

export function serverMessage(message, locale) {
  const entry = messages.get(message);
  if (entry) return entry[locale] ?? message;
  const plugin = typeof message === "string" && /^插件 (.+) 不存在$/.exec(message);
  if (!plugin) return message;
  const name = plugin[1];
  return {
    en: `Plugin ${name} not found.`,
    "zh-cn": `找不到插件 ${name}。`,
    "zh-tw": `找不到外掛 ${name}。`,
    ja: `プラグイン「${name}」が見つかりません。`,
  }[locale] ?? message;
}
