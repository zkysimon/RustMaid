"""Python execution shared by the owner command and the two plugin dialects."""
import ast
import io
import textwrap
import traceback
from functools import partial


async def _execute(code, event, client, output=None, display=False):
    # Never redirect process-wide stdout while other plugin callbacks are running.
    env = dict(globals(), bot=client, client=client, event=event, e=event, message=event,
               msg=event, context=event, reply=getattr(event, "reply_to_message", None),
               chat=getattr(event, "chat", None))
    if output is not None:
        env["print"] = partial(print, file=output)
    if display:
        try:
            ast.parse(code, mode="eval")
        except SyntaxError:
            pass
        else:
            code = "return (" + code + "\n)"
    source = "async def __aexec():\n    pass\n" + textwrap.indent(code, "    ")
    exec(compile(source, "<eval>", "exec"), env)
    return await env["__aexec"]()


async def aexec(code, event, client):
    return await _execute(code, event, client)


async def evaluate(code, message, client, display=True):
    output = io.StringIO()
    try:
        result = await _execute(code, message, client, output, display)
        return output.getvalue() or (str(result) if display and result is not None else "Success")
    except Exception:
        return traceback.format_exc()


async def run_eval(cmd: str, message=None) -> str:
    return await evaluate(cmd, message, _bot, display=False)
