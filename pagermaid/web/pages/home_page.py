from amis import (
    Page,
    PageSchema,
    Html,
    Property,
    Service,
    Flex,
    ActionType,
    LevelEnum,
    Divider,
    Log,
    Alert,
    Form,
    Dialog,
    Select,
    Group,
    InputText,
    DisplayModeEnum,
    Horizontal,
)

from pagermaid.web.html import PRODUCT_NAME, get_logo

logo = Html(html=get_logo())
select_log_num = Select(
    label="日志数量",
    name="log_num",
    value=100,
    options=[{"label": n, "value": n} for n in range(100, 501, 100)],
)

log_page = Log(
    autoScroll=True,
    placeholder="暂无日志数据...",
    operation=["stop", "showLineNumber", "filter"],
    source={
        "method": "get",
        "url": "/pagermaid/api/log?num=${log_num | default:100}",
    },
)

cmd_input = Form(
    mode=DisplayModeEnum.horizontal,
    horizontal=Horizontal(left=0),
    wrapWithPanel=False,
    body=[
        InputText(
            name="command",
            required=True,
            clearable=True,
            addOn=ActionType.Dialog(
                label="执行",
                level=LevelEnum.primary,
                dialog=Dialog(
                    title="命令执行结果",
                    size="xl",
                    body=Log(
                        autoScroll=True,
                        placeholder="执行命令中，请稍候...",
                        operation=["stop", "showLineNumber", "filter"],
                        source={
                            "method": "get",
                            "url": "/pagermaid/api/run_sh?cmd=${command | raw}",
                        },
                    ),
                ),
            ),
        )
    ],
)
eval_input = Form(
    mode=DisplayModeEnum.horizontal,
    horizontal=Horizontal(left=0),
    wrapWithPanel=False,
    body=[
        InputText(
            name="command",
            required=True,
            clearable=True,
            addOn=ActionType.Dialog(
                label="执行",
                level=LevelEnum.primary,
                dialog=Dialog(
                    title="命令执行结果",
                    size="xl",
                    body=Log(
                        autoScroll=True,
                        placeholder="执行命令中，请稍候...",
                        operation=["stop", "showLineNumber", "filter"],
                        source={
                            "method": "get",
                            "url": "/pagermaid/api/run_eval?cmd=${command | raw}",
                        },
                    ),
                ),
            ),
        )
    ],
)

operation_button = Flex(
    justify="center",
    items=[
        ActionType.Url(label="扫码登录", url="/web_login"),
        ActionType.Url(label="通行密钥登录", url="/web_login_passkey", className="m-l"),
        ActionType.Ajax(
            className="m-l",
            label="更新",
            api="post:/pagermaid/api/bot_update",
            confirmText=f"该操作会更新 {PRODUCT_NAME} ，请在更新完成后手动重启，请确认执行该操作",
            level=LevelEnum.info,
        ),
        ActionType.Ajax(
            label="重启",
            className="m-l",
            api="post:/pagermaid/api/bot_restart",
            confirmText=f"该操作会重启 {PRODUCT_NAME} ，请耐心等待重启",
            level=LevelEnum.danger,
        ),
        ActionType.Dialog(
            label="日志",
            className="m-l",
            level=LevelEnum.primary,
            dialog=Dialog(
                title="查看日志",
                size="xl",
                actions=[],
                body=[
                    Alert(
                        level=LevelEnum.info,
                        body='查看最近最多500条日志，不会自动刷新，需要手动点击两次"暂停键"来进行刷新。',
                    ),
                    Form(body=[Group(body=[select_log_num]), log_page]),
                ],
            ),
        ),
        ActionType.Dialog(
            label="shell",
            className="m-l",
            level=LevelEnum.warning,
            dialog=Dialog(title="shell", size="lg", actions=[], body=[cmd_input]),
        ),
        ActionType.Dialog(
            label="eval",
            className="m-l",
            level=LevelEnum.warning,
            dialog=Dialog(title="eval", size="lg", actions=[], body=[eval_input]),
        ),
    ],
)

status = Service(
    api="/pagermaid/api/status",
    body=Property(
        title="运行信息",
        column=2,
        items=[
            Property.Item(label="Bot 版本", content="${version}"),
            Property.Item(label="Bot 运行时间", content="${run_time}"),
            Property.Item(label="CPU占用率", content="${cpu_percent}"),
            Property.Item(label="RAM占用率", content="${ram_percent}"),
            Property.Item(label="SWAP占用率", content="${swap_percent}", span=2),
        ],
    ),
)

page_detail = Page(title="", body=[logo, operation_button, Divider(), status])
page = PageSchema(
    url="/home", label="首页", icon="fa fa-home", isDefaultPage=True, schema=page_detail
)
