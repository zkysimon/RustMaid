def status_change(url: str, identity: dict[str, str]) -> dict:
    """AMIS switch action for updating a plugin or group by its row identity."""
    request = {
        "url": url,
        "method": "post",
        "dataType": "json",
        "data": {**identity, "status": "${IF(event.data.value, 1, 0)}"},
    }
    args = {
        "api": request,
        "onSuccess": {"type": "tpl", "tpl": "${payload.msg}"},
        "onError": {"type": "tpl", "tpl": "操作失败"},
        "status": "${event.data.value}",
        **identity,
    }
    return {"change": {"actions": [{"actionType": "ajax", "args": args}]}}
