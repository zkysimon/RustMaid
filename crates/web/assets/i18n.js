// Keep each label and its translations together. Order: English, 简中, 繁中, 日本語.
const labels = {
  language: ["Panel language", "面板语言", "面板語言", "画面の言語"],
  auto: ["Automatic", "自动", "自動", "自動"],
  menu: ["Menu", "菜单", "選單", "メニュー"],
  overview: ["Overview", "运行概览", "執行概覽", "概要"],
  commands: ["Commands", "命令列表", "指令列表", "コマンド一覧"],
  aliases: ["Aliases", "命令别名", "指令別名", "エイリアス"],
  plugins: ["Plugins", "插件管理", "外掛管理", "プラグイン"],
  groups: ["Ignored groups", "忽略群组", "忽略的群組", "無視するグループ"],
  logs: ["Logs", "运行日志", "執行記錄", "ログ"],
  telegramLogin: ["Telegram login", "Telegram 登录", "Telegram 登入", "Telegram ログイン"],
  passkeyLogin: ["Passkey login", "通行密钥登录", "通行密鑰登入", "パスキーログイン"],
  loading: ["Loading…", "正在加载…", "載入中…", "読み込み中…"],
  refresh: ["Refresh", "刷新", "重新整理", "更新"],
  connected: ["Telegram connected", "Telegram 已连接", "Telegram 已連線", "Telegram に接続中"],
  disconnected: ["Telegram offline", "Telegram 未连接", "Telegram 未連線", "Telegram 未接続"],
  unknown: ["Connection unknown", "连接状态未知", "連線狀態未知", "接続状態が不明です"],
  uptime: ["Uptime", "运行时间", "執行時間", "稼働時間"],
  lastUpdate: ["Last update", "最近收到更新", "上次收到更新", "最終受信"],
  never: ["No updates yet", "尚未收到更新", "尚未收到更新", "まだ受信していません"],
  traffic: ["Telegram updates", "消息处理", "訊息處理", "更新の処理状況"],
  viewLogs: ["View logs", "查看日志", "檢視記錄", "ログを表示"],
  received: ["Received", "接收总数", "接收總數", "受信総数"],
  completed: ["Completed", "已完成", "已完成", "完了"],
  processing: ["In progress", "处理中", "處理中", "処理中"],
  failed: ["Failed", "失败", "失敗", "失敗"],
  runtime: ["Plugin activity", "插件运行情况", "外掛執行狀況", "プラグインの稼働状況"],
  managePlugins: ["Manage", "管理插件", "管理外掛", "管理"],
  installed: ["Installed plugins", "已安装插件", "已安裝外掛", "インストール済み"],
  reloads: ["Reloads", "重载次数", "重新載入次數", "再読み込み回数"],
  recoveries: ["Worker restarts", "工作进程重启次数", "工作處理序重啟次數", "ワーカーの再起動回数"],
  pluginErrors: ["Plugin load errors", "插件加载错误", "外掛載入錯誤", "プラグインの読み込みエラー"],
  raw: ["Diagnostic data", "查看诊断数据", "檢視診斷資料", "診断データを表示"],
  update: ["Update", "更新", "更新", "アップデート"],
  restart: ["Restart", "重启", "重新啟動", "再起動"],
  confirmRestart: ["Restart RustMaid now?", "现在重启 RustMaid 吗？", "現在要重新啟動 RustMaid 嗎？", "RustMaid を再起動しますか？"],
  confirmUpdate: ["Update RustMaid now?", "现在更新 RustMaid 吗？", "現在要更新 RustMaid 嗎？", "RustMaid をアップデートしますか？"],
  restarted: ["Restart requested.", "已请求重启。", "已要求重新啟動。", "再起動をリクエストしました。"],
  updated: ["Update complete.", "更新完成。", "更新完成。", "アップデートが完了しました。"],
  command: ["Command", "命令", "指令", "コマンド"],
  plugin: ["Plugin", "插件", "外掛", "プラグイン"],
  usage: ["Usage", "用法", "用法", "使い方"],
  builtin: ["Built-in", "内置模块", "內建模組", "組み込み"],
  filter: ["Search commands, plugins or descriptions", "搜索命令、插件或说明", "搜尋指令、外掛或說明", "コマンド、プラグイン、説明を検索"],
  count: ["{} commands", "共 {} 条命令", "共 {} 個指令", "コマンド {} 件"],
  empty: ["No entries.", "暂无记录。", "尚無記錄。", "項目がありません。"],
  noResults: ["No matches. Try a different search.", "没有匹配项，请尝试其他关键词。", "查無結果，請嘗試其他關鍵字。", "一致する項目がありません。検索語を変えてください。"],
  actions: ["Actions", "操作", "操作", "操作"],
  mapping: ["Command aliases", "别名设置", "別名設定", "コマンドの別名"],
  alias: ["Alias", "别名", "別名", "エイリアス"],
  addAlias: ["Add alias", "添加别名", "新增別名", "別名を追加"],
  noAliases: ["Add an alias to rename a command.", "添加别名后，就能用新名称调用命令。", "新增別名後，就能用新名稱呼叫指令。", "別名を追加すると、別の名前でコマンドを呼び出せます。"],
  saveAliases: ["Save aliases", "保存别名", "儲存別名", "別名を保存"],
  savedAliases: ["Aliases saved.", "别名已保存。", "已儲存別名。", "別名を保存しました。"],
  duplicate: ["Use each command only once.", "同一条命令只能填写一次。", "同一個指令只能填寫一次。", "同じコマンドは一度だけ指定してください。"],
  test: ["Test saved aliases", "测试已保存的别名", "測試已儲存的別名", "保存済みの別名をテスト"],
  message: ["Enter a message", "输入测试消息", "輸入測試訊息", "テストメッセージを入力"],
  preview: ["Preview", "预览", "預覽", "プレビュー"],
  local: ["Local plugins", "本地插件", "本機外掛", "ローカルプラグイン"],
  noPlugins: ["Install your first plugin from the catalog below.", "可从下方目录安装第一个插件。", "可從下方目錄安裝第一個外掛。", "下のカタログからプラグインをインストールできます。"],
  catalog: ["Plugin catalog", "插件目录", "外掛目錄", "プラグインカタログ"],
  reload: ["Reload plugins", "重载插件", "重新載入外掛", "再読み込み"],
  reloaded: ["Plugins reloaded.", "插件已重载。", "已重新載入外掛。", "プラグインを再読み込みしました。"],
  pattern: ["Plugin name or pattern", "插件名或匹配模式", "外掛名稱或比對模式", "名前または検索パターン"],
  search: ["Search", "搜索", "搜尋", "検索"],
  version: ["Version", "版本", "版本", "バージョン"],
  state: ["State", "状态", "狀態", "状態"],
  description: ["Description", "说明", "說明", "説明"],
  maintainer: ["Maintainer", "维护者", "維護者", "メンテナー"],
  source: ["Source", "来源", "來源", "配布元"],
  section: ["Category", "分类", "分類", "カテゴリー"],
  size: ["Size", "大小", "大小", "サイズ"],
  error: ["Error", "错误", "錯誤", "エラー"],
  details: ["Details", "详情", "詳細資料", "詳細"],
  settings: ["Settings", "设置", "設定", "設定"],
  enabled: ["Enabled", "已启用", "已啟用", "有効"],
  disabled: ["Disabled", "已停用", "已停用", "無効"],
  enable: ["Enable", "启用", "啟用", "有効にする"],
  disable: ["Disable", "停用", "停用", "無効にする"],
  remove: ["Remove", "移除", "移除", "削除"],
  install: ["Install", "安装", "安裝", "インストール"],
  uninstall: ["Uninstall", "卸载", "解除安裝", "アンインストール"],
  confirmRemove: ["Remove {}?", "移除 {} 吗？", "要移除 {} 嗎？", "{} を削除しますか？"],
  confirmUninstall: ["Uninstall {}?", "卸载 {} 吗？", "要解除安裝 {} 嗎？", "{} をアンインストールしますか？"],
  pluginSettings: ["Settings for {}", "{} 设置", "{} 設定", "{} の設定"],
  key: ["Setting key", "配置键", "設定鍵", "設定キー"],
  value: ["Value", "配置值", "設定值", "値"],
  read: ["Read", "读取", "讀取", "読み込む"],
  save: ["Save", "保存", "儲存", "保存"],
  unset: ["Unset", "删除配置", "刪除設定", "設定を削除"],
  settingNote: ["Use a key this plugin reads.", "请使用该插件支持的配置键。", "請使用此外掛支援的設定鍵。", "プラグインが対応するキーを指定してください。"],
  noValue: ["No value stored.", "此键尚未设置。", "尚未設定此鍵。", "値が設定されていません。"],
  loaded: ["Value loaded.", "已读取配置。", "已讀取設定。", "値を読み込みました。"],
  removed: ["Value removed.", "已删除配置。", "已刪除設定。", "設定を削除しました。"],
  saved: ["Value saved.", "已保存配置。", "已儲存設定。", "設定を保存しました。"],
  close: ["Close", "关闭", "關閉", "閉じる"],
  groupId: ["Telegram group ID", "Telegram 群组 ID", "Telegram 群組 ID", "Telegram グループ ID"],
  name: ["Name", "名称", "名稱", "名前"],
  ignore: ["Ignore group", "忽略群组", "忽略群組", "グループを無視"],
  unignore: ["Stop ignoring", "取消忽略", "取消忽略", "無視を解除"],
  clear: ["Clear ignored groups", "清空忽略列表", "清空忽略清單", "無視リストを消去"],
  confirmClear: ["Stop ignoring all groups?", "取消忽略所有群组吗？", "要取消忽略所有群組嗎？", "すべてのグループの無視を解除しますか？"],
  noGroups: ["No groups are being ignored.", "当前没有忽略任何群组。", "目前沒有忽略任何群組。", "無視しているグループはありません。"],
  lines: ["Last lines", "末尾行数", "最後幾行", "末尾の行数"],
  noLogs: ["No log entries yet.", "暂无运行日志。", "尚無執行記錄。", "ログはまだありません。"],
  loginTitle: ["Console sign-in", "登录控制台", "登入控制台", "管理画面にログイン"],
  webKey: ["Web secret key", "网页访问密钥", "網頁存取密鑰", "Web シークレットキー"],
  signIn: ["Sign in", "登录", "登入", "ログイン"],
  accountTitle: ["Telegram account", "登录 Telegram 账号", "登入 Telegram 帳號", "Telegram にログイン"],
  currentSession: ["Signed in as ID {}. Your current session stays active until you confirm.", "当前账号 ID 为 {}。确认替换前，原会话会保持在线。", "目前帳號 ID 為 {}。確認替換前，原工作階段會保持連線。", "現在のアカウント ID は {} です。確認するまで元のセッションを維持します。"],
  stringSession: ["STRING_SESSION overrides the local session. Unset it and restart RustMaid to use a session file.", "当前使用 STRING_SESSION。请先移除该环境变量并重启 RustMaid，再使用本地会话文件。", "目前使用 STRING_SESSION。請先移除該環境變數並重新啟動 RustMaid，再使用本機工作階段檔案。", "STRING_SESSION が優先されます。環境変数を解除し、RustMaid を再起動するとローカルファイルが使えます。"],
  verifiedSession: ["Verified Telegram ID {}.", "已验证新会话，账号 ID 为 {}。", "已驗證新工作階段，帳號 ID 為 {}。", "Telegram ID {} を確認しました。"],
  replaceNote: ["Check the ID. RustMaid will restart with this session and keep the current plugins, data and sudo permissions.", "请核对账号 ID。替换后 RustMaid 会自动重启，沿用当前插件、数据和 sudo 权限。", "請核對帳號 ID。替換後 RustMaid 會自動重新啟動，沿用目前的外掛、資料和 sudo 權限。", "ID を確認してください。RustMaid はこのセッションで再起動し、現在のプラグイン、データ、sudo 権限を引き継ぎます。"],
  replaceSession: ["Replace session and restart", "替换会话并重启", "替換工作階段並重新啟動", "セッションを置き換えて再起動"],
  switchingSession: ["Session saved. Waiting for RustMaid to reconnect…", "新会话已保存，正在等待 RustMaid 重新连接…", "新工作階段已儲存，正在等候 RustMaid 重新連線…", "セッションを保存しました。RustMaid の再接続を待っています…"],
  replaceFailed: ["Could not replace the session. RustMaid is restarting with the old session.", "替换失败，RustMaid 正在使用原会话重启。", "替換失敗，RustMaid 正在使用原工作階段重新啟動。", "置き換えに失敗しました。元のセッションで再起動しています。"],
  restartTimeout: ["Could not confirm the new connection. Check the RustMaid log.", "尚未确认新会话已连接，请查看 RustMaid 日志。", "尚未確認新工作階段已連線，請查看 RustMaid 日誌。", "再接続を確認できません。RustMaid のログを確認してください。"],
  qr: ["Show QR code", "扫码登录", "掃碼登入", "QR コード"],
  passkey: ["Use a passkey", "使用通行密钥", "使用通行密鑰", "パスキー"],
  scan: ["Scan with Telegram", "用 Telegram 扫描二维码", "用 Telegram 掃描 QR 碼", "Telegram でスキャン"],
  phone: ["Phone number", "手机号码", "手機號碼", "電話番号"],
  sendCode: ["Send login code", "发送验证码", "傳送驗證碼", "認証コードを送信"],
  code: ["Telegram login code", "Telegram 验证码", "Telegram 驗證碼", "Telegram の認証コード"],
  verifyCode: ["Verify code", "验证登录码", "驗證登入碼", "コードを確認"],
  password: ["Two-step verification password", "两步验证密码", "兩步驗證密碼", "二段階認証パスワード"],
  hint: ["Hint: {}", "提示：{}", "提示：{}", "ヒント：{}"],
  verifyPassword: ["Verify password", "验证密码", "驗證密碼", "パスワードを確認"],
  retry: ["Use another method", "其他登录方式", "其他登入方式", "別の方法でログイン"],
  back: ["Back to console", "返回控制台", "返回控制台", "管理画面に戻る"],
  secure: ["Use a browser with passkey support over HTTPS or localhost.", "请使用支持通行密钥的浏览器并通过 HTTPS 或 localhost 访问。", "請使用支援通行密鑰的瀏覽器並透過 HTTPS 或 localhost 存取。", "パスキー対応ブラウザーで HTTPS または localhost を使用してください。"],
  cancelled: ["No passkey selected.", "未选择通行密钥。", "未選取通行密鑰。", "パスキーが選択されていません。"],
  requestFailed: ["Request failed. Check the connection and try again.", "请求失败，请检查连接后重试。", "請求失敗，請檢查連線後重試。", "通信に失敗しました。接続を確認して再試行してください。"],
};

const names = {en: "English", "zh-cn": "简体中文", "zh-tw": "繁體中文", ja: "日本語"};
const locales = Object.keys(names);
const select = document.getElementById("language");
const storageKey = "rustmaid.language";
const configured = document.documentElement.dataset.language;
export let locale;

function browserLanguage() {
  for (const tag of navigator.languages) {
    const base = tag.toLowerCase().split("-")[0];
    if (base === "zh") return /-(hant|tw|hk|mo)\b/i.test(tag) ? "zh-tw" : "zh-cn";
    if (locales.includes(base)) return base;
  }
  return "en";
}

export function t(key, value) {
  const label = labels[key][locales.indexOf(locale)];
  return value === undefined ? label : label.replace("{}", () => value);
}

export function translate(element, key) {
  element.dataset.i18n = key;
  element.textContent = t(key);
  if (element.dataset.icon) addIcon(element);
}

function addIcon(element) {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  const use = document.createElementNS(svg.namespaceURI, "use");
  svg.classList.add("icon");
  svg.setAttribute("aria-hidden", "true");
  use.setAttribute("href", "/pagermaid/assets/icons.svg#" + element.dataset.icon);
  svg.append(use);
  element.prepend(svg);
}

function apply(preference) {
  const fallback = locales.includes(configured) ? configured : browserLanguage();
  const manual = locales.includes(preference);
  locale = manual ? preference : fallback;
  document.documentElement.lang = locale;
  select.replaceChildren(new Option(t("auto") + " (" + names[fallback] + ")", ""));
  for (const [id, name] of Object.entries(names)) select.add(new Option(name, id));
  select.value = manual ? preference : "";
  for (const node of document.querySelectorAll("[data-i18n]")) translate(node, node.dataset.i18n);
  for (const node of document.querySelectorAll("[data-placeholder]")) node.placeholder = t(node.dataset.placeholder);
  for (const node of document.querySelectorAll("[data-alt]")) node.alt = t(node.dataset.alt);
  for (const node of document.querySelectorAll("[data-aria]")) {
    node.setAttribute("aria-label", t(node.dataset.aria));
    if (node.matches("button")) node.title = t(node.dataset.aria);
  }
  document.title = document.querySelector("h1").textContent + " · RustMaid";
}

let preference;
try { preference = localStorage.getItem(storageKey); } catch { /* Storage may be disabled. */ }
for (const node of document.querySelectorAll("[data-icon]:not([data-i18n])")) addIcon(node);
apply(preference);
select.addEventListener("change", () => {
  try { localStorage.setItem(storageKey, select.value); } catch { /* Keep this page usable. */ }
  apply(select.value);
  window.dispatchEvent(new Event("localechange"));
});
