//! Build the legacy page models with the optional AMIS package on first access.
use pyo3::{
    exceptions::PyAttributeError,
    prelude::*,
    types::{PyDict, PyList, PyString},
};
use serde_json::{json, Value};

use crate::{annotate, export, function_exports, insert_module, item, new_module};

const PACKAGE: &str = "pagermaid.web.pages";
const LEAVES: &[&str] = &[
    "_actions",
    "command_alias",
    "help",
    "home_page",
    "ignore_groups",
    "login",
    "main",
    "plugin_local_manage",
    "plugin_remote_manage",
];

fn exports(leaf: &str) -> (&'static [&'static str], &'static [&'static str]) {
    match leaf {
        "pages" => (&["admin_app", "blank_page", "login_page"], &[]),
        "command_alias" => (
            &["main_form", "test_form", "tips", "page"],
            &[
                "Form",
                "InputSubForm",
                "InputText",
                "Static",
                "Alert",
                "PageSchema",
                "Page",
            ],
        ),
        "help" => (
            &["page"],
            &["Page", "PageSchema", "TableColumn", "TableCRUD"],
        ),
        "home_page" => (
            &[
                "logo",
                "select_log_num",
                "log_page",
                "operation_button",
                "status",
                "page_detail",
                "page",
            ],
            &[
                "Page",
                "PageSchema",
                "Html",
                "Property",
                "Service",
                "Flex",
                "ActionType",
                "LevelEnum",
                "Divider",
                "Log",
                "Alert",
                "Form",
                "Dialog",
                "Select",
                "Group",
                "InputText",
                "DisplayModeEnum",
                "Horizontal",
            ],
        ),
        "ignore_groups" | "plugin_local_manage" | "plugin_remote_manage" => (
            &["card", "cards_curd", "page"],
            &[
                "InputText",
                "Switch",
                "Card",
                "CardsCRUD",
                "PageSchema",
                "Page",
            ],
        ),
        "login" => (
            &["logo", "login_api", "login_form", "body", "login_page"],
            &[
                "Form",
                "InputPassword",
                "DisplayModeEnum",
                "Horizontal",
                "Remark",
                "Html",
                "Page",
                "AmisAPI",
                "Wrapper",
            ],
        ),
        "main" => (
            &[
                "github_logo",
                "header",
                "admin_app",
                "blank_page",
                "command_alias_page",
                "help_page",
                "home_page",
                "ignore_groups_page",
                "plugin_local_manage_page",
                "plugin_remote_manage_page",
            ],
            &["App", "Flex", "Page", "PageSchema", "Tpl"],
        ),
        _ => (&[], &[]),
    }
}

#[pyfunction]
fn status_change<'py>(url: &str, identity: &Bound<'py, PyDict>) -> PyResult<Bound<'py, PyAny>> {
    let py = identity.py();
    let action = json!({"change":{"actions":[{"actionType":"ajax","args":{
        "api":{"url":url,"method":"post","dataType":"json"},
        "onSuccess":{"type":"tpl","tpl":"${payload.msg}"},
        "onError":{"type":"tpl","tpl":"操作失败"},"status":"${event.data.value}"
    }}]}});
    let result = py
        .import("json")?
        .call_method1("loads", (action.to_string(),))?;
    let args = result
        .get_item("change")?
        .get_item("actions")?
        .get_item(0)?
        .get_item("args")?;
    let data = identity.copy()?;
    data.set_item("status", "${IF(event.data.value, 1, 0)}")?;
    args.get_item("api")?.set_item("data", data)?;
    args.downcast::<PyDict>()?.update(identity.as_mapping())?;
    Ok(result)
}

type Node<'py> = Bound<'py, PyAny>;

struct Models<'py> {
    module: Bound<'py, PyModule>,
    amis: Bound<'py, PyModule>,
    fields: Bound<'py, PyDict>,
}

impl<'py> Models<'py> {
    fn node(&self, class: &str, attrs: Value, links: &[(&str, &Node<'py>)]) -> PyResult<Node<'py>> {
        let kwargs = self
            .module
            .py()
            .import("json")?
            .call_method1("loads", (attrs.to_string(),))?
            .downcast_into::<PyDict>()?;
        for &(key, value) in links {
            kwargs.set_item(key, value)?;
        }
        let model = match class.split_once('.') {
            Some((outer, inner)) => self.amis.getattr(outer)?.getattr(inner)?,
            None => self.amis.getattr(class)?,
        };
        // A PyO3 caller need not have a Python frame. Resolve the optional
        // package's deferred Pydantic annotations in AMIS's own namespace.
        if !model.getattr("__pydantic_complete__")?.is_truthy()? {
            let options = PyDict::new(self.module.py());
            options.set_item("_parent_namespace_depth", 0)?;
            options.set_item("_types_namespace", self.amis.dict())?;
            model.call_method("model_rebuild", (), Some(&options))?;
        }
        model.call((), Some(&kwargs))
    }

    fn put(
        &self,
        name: &str,
        class: &str,
        attrs: Value,
        links: &[(&str, &Node<'py>)],
    ) -> PyResult<Node<'py>> {
        let obj = self.node(class, attrs, links)?;
        self.fields.set_item(name, &obj)?;
        Ok(obj)
    }

    fn list<const N: usize>(&self, nodes: [Node<'py>; N]) -> PyResult<Node<'py>> {
        Ok(PyList::new(self.module.py(), nodes)?.into_any())
    }

    fn page(&self, url: &str, label: &str, icon: &str, detail: Node<'py>) -> PyResult<()> {
        let mut attrs = json!({"url":url,"label":label,"icon":icon});
        if url == "/home" {
            attrs["isDefaultPage"] = true.into();
        }
        self.put("page", "PageSchema", attrs, &[("schema", &detail)])?;
        Ok(())
    }

    fn logo(&self) -> PyResult<Node<'py>> {
        self.put(
            "logo",
            "Html",
            json!({}),
            &[("html", &self.module.call_method0("get_logo")?)],
        )
    }

    fn login(&self) -> PyResult<()> {
        let logo = self.logo()?;
        // The console's first-party session cookie also works with AMIS.
        let api = self.put(
            "login_api",
            "AmisAPI",
            json!({"method":"post","url":"/pagermaid/api/login"}),
            &[],
        )?;
        let remark = self.node(
            "Remark",
            json!({"shape":"circle","content":"登录密码"}),
            &[],
        )?;
        let password = self.node(
            "InputPassword",
            json!({"name":"password","label":"密码"}),
            &[("labelRemark", &remark)],
        )?;
        let form = self.put("login_form", "Form", json!({
            "title":"","mode":"horizontal","horizontal":{"left":3,"right":9,"offset":5},"redirect":"/admin"
        }), &[("api", &api), ("body", &self.list([password])?)])?;
        let body = self.put(
            "body",
            "Wrapper",
            json!({"className":"w-2/5 mx-auto my-0 m:w-full"}),
            &[("body", &form)],
        )?;
        self.put(
            "login_page",
            "Page",
            json!({"title":""}),
            &[("body", &self.list([logo, body])?)],
        )?;
        Ok(())
    }

    fn help(&self) -> PyResult<()> {
        let table = self.node(
            "TableCRUD",
            json!({
                "api":"get:/pagermaid/api/help","loadDataOnce":true,"syncLocation":false,
                "columns":[{"name":"command","label":"命令","type":"text"},
                    {"name":"use","label":"用法","type":"text","className":"whitespace-pre-line"}]
            }),
            &[],
        )?;
        let detail = self.node("Page", json!({"title":"命令帮助"}), &[("body", &table)])?;
        self.page(
            "/bot_config/help",
            "命令帮助",
            "fa fa-question-circle",
            detail,
        )
    }

    fn aliases(&self) -> PyResult<()> {
        let input = |name: &str, label: &str| {
            self.node(
                "InputText",
                json!({"name":name,"label":label,"required":true}),
                &[],
            )
        };
        let fields = self.list([input("alias", "命令别名")?, input("command", "原命令")?])?;
        let subform = self.node("Form", json!({"title":"命令别名"}), &[("body", &fields)])?;
        let items = self.node("InputSubForm",json!({
            "name":"items","label":"已设置的命令别名","multiple":true,"btnLabel":"${alias} >> ${command}",
            "draggable":true,"addable":true,"removable":true,"addButtonText":"添加命令别名","showErrorMsg":false
        }), &[("form",&subform)])?;
        let form = self.put("main_form", "Form", json!({
            "title":"命令别名","initApi":"get:/pagermaid/api/command_alias","api":"post:/pagermaid/api/command_alias","submitText":"保存"
        }), &[("body",&self.list([items])?)])?;
        let preview = self.node("Static", json!({
            "name":"new_msg","label":"命令别名修改后消息","className":"text-red-600","visibleOn":"typeof data.new_msg !== 'undefined'"
        }), &[])?;
        let test = self.put("test_form", "Form", json!({
            "title":"测试","api":"get:/pagermaid/api/test_command_alias?message=${message}","submitText":"测试"
        }), &[("body",&self.list([input("message","测试消息（无需输入命令前缀）")?, preview])?)])?;
        let tips = self.put("tips", "Alert", json!({"level":"info"}), &[])?;
        let detail = self.node(
            "Page",
            json!({"title":""}),
            &[("body", &self.list([tips, form, test])?)],
        )?;
        self.page(
            "/bot_config/command_alias",
            "命令别名",
            "fa fa-link",
            detail,
        )
    }

    fn cards(&self, leaf: &str) -> PyResult<()> {
        let (url, label, icon, list, toggle, field, on, off) = match leaf {
            "ignore_groups" => (
                "/bot_config/ignore_groups",
                "忽略群组",
                "fa fa-ban",
                "get_ignore_group_list",
                "set_ignore_group_status",
                "id",
                "已忽略",
                "未忽略",
            ),
            "plugin_local_manage" => (
                "/plugins/local",
                "本地插件管理",
                "fa fa-database",
                "get_local_plugins",
                "set_local_plugin_status",
                "plugin",
                "启用",
                "禁用",
            ),
            _ => (
                "/plugins/remote",
                "插件仓库",
                "fa fa-cloud-download",
                "get_remote_plugins",
                "set_remote_plugin_status",
                "plugin",
                "已安装",
                "未安装",
            ),
        };
        let group = field == "id";
        let title = if group { "$title" } else { "$name" };
        let mut header =
            json!({"title":title,"avatarText":title,"avatarTextClassName":"overflow-hidden"});
        if group || leaf == "plugin_remote_manage" {
            header["description"] = if group { "$id" } else { "$des" }.into();
        }
        let identity = PyDict::new(self.module.py());
        identity.set_item(field, if group { "${id}" } else { "${name}" })?;
        let change = self.module.call_method1(
            "status_change",
            (format!("/pagermaid/api/{toggle}"), identity),
        )?;
        let switch = self.node(
            "Switch",
            json!({"name":"enable","value":"${status}","onText":on,"offText":off}),
            &[("onEvent", &change)],
        )?;
        let card = self.put(
            "card",
            "Card",
            json!({"header":header,"actions":[]}),
            &[("toolbar", &self.list([switch])?)],
        )?;
        let name = if group { "群组名" } else { "插件名" };
        let mut filter = vec![json!({"type":"input-text","name":"keywords_name","label":name})];
        let source = match leaf {
            "ignore_groups" => "${groups | filter:title:match:keywords_name}",
            "plugin_remote_manage" => {
                filter.push(
                    json!({"type":"input-text","name":"keywords_description","label":"插件描述"}),
                );
                "${rows | filter:name:match:keywords_name | filter:des:match:keywords_description}"
            }
            _ => "${rows | filter:name:match:keywords_name}",
        };
        let grid = self.put("cards_curd", "CardsCRUD", json!({
            "title":"","mode":"cards","api":format!("/pagermaid/api/{list}"),"loadDataOnce":true,
            "source":source,"filter":{"body":filter},"syncLocation":false,"perPage":12,
            "autoJumpToTopOnPagerChange":true,"footerToolbar":["switch-per-page","pagination"],"columnsCount":3,
            "placeholder":if group {"群组列表为空"} else {"暂无插件信息"}
        }), &[("card", &card)])?;
        let mut page = json!({"title":label});
        if group {
            page["subTitle"] = "忽略后，Bot 不再响应指定群组的消息".into();
        }
        let detail = self.node("Page", page, &[("body", &grid)])?;
        self.page(url, label, icon, detail)
    }

    fn home(&self) -> PyResult<()> {
        let logo = self.logo()?;
        let select = self.put(
            "select_log_num",
            "Select",
            json!({"name":"log_num","label":"日志数量","value":100,
                "options":(1..=5).map(|n| json!({"label":n*100,"value":n*100})).collect::<Vec<_>>()
            }),
            &[],
        )?;
        let log = self.put("log_page", "Log", json!({"autoScroll":true,"placeholder":"暂无日志数据...",
            "operation":["stop","showLineNumber","filter"],"source":{"method":"get","url":"/pagermaid/api/log?num=${log_num | default:100}"}
        }), &[])?;
        let selectors = self.node("Group", json!({}), &[("body", &self.list([select])?)])?;
        let log_form = self.node(
            "Form",
            json!({}),
            &[("body", &self.list([selectors, log])?)],
        )?;
        let dialog = self.node(
            "Dialog",
            json!({"title":"查看日志","size":"xl","actions":[]}),
            &[("body", &log_form)],
        )?;
        let action = self.node(
            "ActionType.Dialog",
            json!({"label":"日志"}),
            &[("dialog", &dialog)],
        )?;
        let links = [
            self.node(
                "ActionType.Url",
                json!({"label":"扫码登录","url":"/web_login"}),
                &[],
            )?,
            self.node(
                "ActionType.Url",
                json!({"label":"通行密钥登录","url":"/web_login_passkey"}),
                &[],
            )?,
            action,
        ];
        let buttons = self.put(
            "operation_button",
            "Flex",
            json!({"justify":"center"}),
            &[("items", &self.list(links)?)],
        )?;
        let status = self.put("status", "Service", json!({"api":"/pagermaid/api/status","body":{
            "type":"property","title":"运行信息","column":2,"items":[{"label":"Bot 版本","content":"${version}"},
            {"label":"Bot 运行时间","content":"${run_time}"},{"label":"CPU占用率","content":"${cpu_percent}"},
            {"label":"RAM占用率","content":"${ram_percent}"},{"label":"SWAP占用率","content":"${swap_percent}","span":2}]
        }}), &[])?;
        let divider = self.node("Divider", json!({}), &[])?;
        let detail = self.put(
            "page_detail",
            "Page",
            json!({"title":""}),
            &[("body", &self.list([logo, buttons, divider, status])?)],
        )?;
        self.page("/home", "首页", "fa fa-home", detail)
    }

    fn main(&self) -> PyResult<()> {
        let package = self.module.getattr("_pages")?;
        let page = |leaf: &str, name: &str| -> PyResult<Node<'py>> {
            let node = package.getattr(leaf)?.getattr("page")?;
            self.fields.set_item(name, &node)?;
            Ok(node)
        };
        let home = page("home_page", "home_page")?;
        let settings = self.list([
            page("command_alias", "command_alias_page")?,
            page("help", "help_page")?,
            page("ignore_groups", "ignore_groups_page")?,
        ])?;
        let plugins = self.list([
            page("plugin_local_manage", "plugin_local_manage_page")?,
            page("plugin_remote_manage", "plugin_remote_manage_page")?,
        ])?;
        let settings = self.node(
            "PageSchema",
            json!({"label":"Bot 设置","icon":"fa fa-wrench"}),
            &[("children", &settings)],
        )?;
        let plugins = self.node(
            "PageSchema",
            json!({"label":"插件管理","icon":"fa fa-cube"}),
            &[("children", &plugins)],
        )?;
        let menu = self.node(
            "PageSchema",
            json!({}),
            &[("children", &self.list([home, settings, plugins])?)],
        )?;
        let logo = self.put(
            "github_logo",
            "Tpl",
            json!({"className":"w-full"}),
            &[("tpl", &self.module.call_method0("get_github_logo")?)],
        )?;
        let header = self.put(
            "header",
            "Flex",
            json!({"className":"w-full","justify":"flex-end","alignItems":"flex-end"}),
            &[("items", &self.list([logo])?)],
        )?;
        self.put(
            "admin_app",
            "App",
            json!({"brandName":"PagerMaid","logo":"https://xtaolabs.com/pagermaid-logo.png"}),
            &[
                ("header", &header),
                ("pages", &self.list([menu])?),
                ("footer", &self.module.call_method0("get_footer")?),
            ],
        )?;
        self.put(
            "blank_page",
            "Page",
            json!({"title":"PagerMaid 404","body":"404"}),
            &[],
        )?;
        Ok(())
    }
}

#[pyfunction(pass_module, name = "__getattr__")]
fn page_attr<'py>(module: &Bound<'py, PyModule>, name: &str) -> PyResult<Node<'py>> {
    let path = module.name()?;
    let leaf = path.to_str()?.rsplit('.').next().unwrap();
    let (objects, imports) = exports(leaf);
    let py = module.py();
    if imports.contains(&name) {
        let object = py.import("amis")?.getattr(name)?;
        module.setattr(name, &object)?;
        return Ok(object);
    }
    if !objects.contains(&name) {
        return Err(PyAttributeError::new_err(format!(
            "module '{path}' has no attribute '{name}'"
        )));
    }
    if leaf == "pages" {
        let owner = if name == "login_page" {
            "login"
        } else {
            "main"
        };
        let value = module.getattr(owner)?.getattr(name)?;
        module.setattr(name, &value)?;
        return Ok(value);
    }
    let models = Models {
        module: module.clone(),
        amis: py.import("amis")?,
        fields: PyDict::new(py),
    };
    match leaf {
        "command_alias" => models.aliases()?,
        "help" => models.help()?,
        "home_page" => models.home()?,
        "login" => models.login()?,
        "main" => models.main()?,
        _ => models.cards(leaf)?,
    }
    let namespace = module.dict();
    if !namespace.contains(name)? {
        namespace.update(models.fields.as_mapping())?;
    }
    item(&namespace, name)
}

pub(super) fn install<'py>(
    modules: &Bound<'py, PyDict>,
    shared: &Bound<'py, PyDict>,
) -> PyResult<()> {
    let py = modules.py();
    if let Some(existing) = shared.get_item(PACKAGE)? {
        return modules.update(existing.downcast::<PyDict>()?.as_mapping());
    }
    let views = PyDict::new(py);
    let package = new_module(py, PACKAGE)?;
    package.setattr("__all__", exports("pages").0.to_vec())?;
    package.add_function(wrap_pyfunction!(page_attr, &package)?)?;
    insert_module(&views, &package)?;
    let html = item(modules, "pagermaid.web.html")?;
    for &leaf in LEAVES {
        let module = new_module(py, &format!("{PACKAGE}.{leaf}"))?;
        match leaf {
            "_actions" => {
                module.add_function(wrap_pyfunction!(status_change, &module)?)?;
                let glue = item(modules, "pagermaid.static")?.getattr("_async")?;
                function_exports(&module, &glue, &["status_change"])?;
                let func = module.getattr("status_change")?;
                let (dict, text) = (py.get_type::<PyDict>(), py.get_type::<PyString>());
                annotate(&func, Some(("url", &text)), Some(&dict))?;
                annotate(
                    &func,
                    Some(("identity", &dict.get_item((&text, &text))?)),
                    None,
                )?;
            }
            "login" | "home_page" => export(&module, &html, &["get_logo", "PRODUCT_NAME"])?,
            "main" => {
                module.setattr("_pages", &package)?;
                export(
                    &module,
                    &html,
                    &["get_footer", "get_github_logo", "PRODUCT_NAME"],
                )?;
            }
            "ignore_groups" | "plugin_local_manage" | "plugin_remote_manage" => {
                export(&module, &package.getattr("_actions")?, &["status_change"])?
            }
            _ => {}
        }
        let (objects, imports) = exports(leaf);
        if !objects.is_empty() {
            let mut all = objects
                .iter()
                .chain(imports)
                .map(|s| s.to_string())
                .collect::<Vec<_>>();
            for key in module.dict().keys() {
                let key: String = key.extract()?;
                if !key.starts_with('_') {
                    all.push(key);
                }
            }
            module.setattr("__all__", all)?;
            module.add_function(wrap_pyfunction!(page_attr, &module)?)?;
        }
        package.setattr(leaf, &module)?;
        insert_module(&views, &module)?;
    }
    modules.update(views.as_mapping())?;
    shared.set_item(PACKAGE, views)
}
