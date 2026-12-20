from amis import Page, PageSchema, TableColumn, TableCRUD

page = PageSchema(
    url="/bot_config/help",
    icon="fa fa-question-circle",
    label="命令帮助",
    schema=Page(
        title="命令帮助",
        body=TableCRUD(
            api="get:/pagermaid/api/help",
            loadDataOnce=True,
            syncLocation=False,
            columns=[
                TableColumn(name="command", label="命令", type="text"),
                TableColumn(
                    name="use",
                    label="用法",
                    type="text",
                    className="whitespace-pre-line",
                ),
            ],
        ),
    ),
)
