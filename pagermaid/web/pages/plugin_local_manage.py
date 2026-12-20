from amis import InputText, Switch, Card, CardsCRUD, PageSchema, Page

from ._actions import status_change

card = Card(
    header=Card.Header(
        title="$name", avatarText="$name", avatarTextClassName="overflow-hidden"
    ),
    actions=[],
    toolbar=[
        Switch(
            name="enable",
            value="${status}",
            onText="启用",
            offText="禁用",
            onEvent=status_change("/pagermaid/api/set_local_plugin_status", {"plugin": "${name}"}),
        )
    ],
)
cards_curd = CardsCRUD(
    mode="cards",
    title="",
    syncLocation=False,
    api="/pagermaid/api/get_local_plugins",
    loadDataOnce=True,
    source="${rows | filter:name:match:keywords_name}",
    filter={"body": [InputText(name="keywords_name", label="插件名")]},
    perPage=12,
    autoJumpToTopOnPagerChange=True,
    placeholder="暂无插件信息",
    footerToolbar=["switch-per-page", "pagination"],
    columnsCount=3,
    card=card,
)
page = PageSchema(
    url="/plugins/local",
    icon="fa fa-database",
    label="本地插件管理",
    schema=Page(title="本地插件管理", body=cards_curd),
)
