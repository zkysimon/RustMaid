"""Compare Python binding rules without invoking plugin or SDK callables."""

import inspect

P = inspect.Parameter
POSITIONAL = (P.POSITIONAL_ONLY, P.POSITIONAL_OR_KEYWORD)
KEYWORD = (P.POSITIONAL_OR_KEYWORD, P.KEYWORD_ONLY)


class Default(str):
    def __repr__(self):
        return str(self)


def signature(data):
    return inspect.Signature(
        [
            P(
                row[0],
                getattr(P, row[1]),
                default=Default(row[2]) if len(row) == 3 else P.empty,
            )
            for row in data["parameters"]
        ]
    )


def bound(sig):
    params = list(sig.parameters.values())
    if params and params[0].kind in POSITIONAL:
        return sig.replace(parameters=params[1:])
    return sig


def bind(sig, args, kwargs):
    # A positional-only name may independently appear inside **kwargs. Some
    # supported Python versions incorrectly reject this in Signature.bind when
    # the positional-only parameter was omitted and has a default.
    varkw = next(
        (p.name for p in sig.parameters.values() if p.kind == P.VAR_KEYWORD), None
    )
    extras = {
        name: value
        for name, value in kwargs.items()
        if varkw
        and name in sig.parameters
        and sig.parameters[name].kind == P.POSITIONAL_ONLY
    }
    result = sig.bind(*args, **{k: v for k, v in kwargs.items() if k not in extras})
    if extras:
        result.arguments.setdefault(varkw, {}).update(extras)
    return result


def accepted_calls(old, new):
    """Exercise every positional arity and independent keyword binding constraint.

    For a fixed arity Python rejects a call because a required name is missing,
    or because a single supplied name is duplicate/unexpected. The required
    keyword set and that set plus each optional name cover those cases. One
    extra arity/name covers the unrestricted *args/**kwargs tails.
    """
    old_params = list(old.parameters.values())
    new_params = list(new.parameters.values())
    old_pos = [p for p in old_params if p.kind in POSITIONAL]
    max_pos = len(old_pos)
    if any(p.kind == P.VAR_POSITIONAL for p in old_params):
        max_pos = max(max_pos, sum(p.kind in POSITIONAL for p in new_params)) + 1
    extra_keys = {p.name for p in old_params if p.kind in KEYWORD}
    if any(p.kind == P.VAR_KEYWORD for p in old_params):
        extra_keys.update(old.parameters)
        extra_keys.update(new.parameters)
        spare = "extra_keyword"
        while spare in extra_keys:
            spare += "_"
        extra_keys.add(spare)
    for count in range(max_pos + 1):
        supplied = {p.name for p in old_pos[:count]}
        if any(
            p.kind == P.POSITIONAL_ONLY
            and p.default is P.empty
            and p.name not in supplied
            for p in old_pos
        ):
            continue
        required = {
            p.name
            for p in old_params
            if p.kind in KEYWORD and p.default is P.empty and p.name not in supplied
        }
        args = [f"p{i}" for i in range(count)]
        for extra in [None, *sorted(extra_keys - required)]:
            kwargs = {name: f"k_{name}" for name in sorted(required)}
            if extra:
                kwargs[extra] = f"k_{extra}"
            try:
                original = bind(old, args, kwargs)
            except TypeError:
                continue
            yield args, kwargs, original


def destinations(binding):
    result = {}
    for name, value in binding.arguments.items():
        kind = binding.signature.parameters[name].kind
        if kind == P.VAR_POSITIONAL:
            result.update((item, (kind, name)) for item in value)
        elif kind == P.VAR_KEYWORD:
            result.update((item, (kind, name)) for item in value.values())
        else:
            result[value] = (kind, name)
    return result


def compare_signatures(old, new):
    if old == new:
        return []
    rejected = routed = forwarded = None
    for args, kwargs, original in accepted_calls(old, new):
        call = "(" + ", ".join([*args, *(f"{k}={v}" for k, v in kwargs.items())]) + ")"
        try:
            actual = bind(new, args, kwargs)
        except TypeError as exc:
            rejected = rejected or f"{call}: {exc}"
            continue
        old_names, new_names = destinations(original), destinations(actual)
        for value, (old_kind, old_name) in old_names.items():
            new_kind, new_name = new_names[value]
            if old_kind in (P.VAR_POSITIONAL, P.VAR_KEYWORD) and old_kind == new_kind:
                continue
            if (
                old_name == new_name
                and old_kind not in (P.VAR_POSITIONAL, P.VAR_KEYWORD)
                and new_kind not in (P.VAR_POSITIONAL, P.VAR_KEYWORD)
            ) or old_kind == new_kind == P.POSITIONAL_ONLY:
                continue
            note = f"{call}: {value} goes from {old_name} to {new_name}"
            if new_kind in (P.VAR_POSITIONAL, P.VAR_KEYWORD):
                forwarded = forwarded or note
            else:
                routed = routed or note
    notes = []
    old_pos = [p for p in old.parameters.values() if p.kind in POSITIONAL]
    new_pos = [p for p in new.parameters.values() if p.kind in POSITIONAL]
    for name, parameter in old.parameters.items():
        other = new.parameters.get(name)
        if parameter.kind == P.POSITIONAL_ONLY and old_pos.index(parameter) < len(
            new_pos
        ):
            other = new_pos[old_pos.index(parameter)]
        if (
            parameter.default is not P.empty
            and other is not None
            and other.default is not P.empty
            and parameter.default != other.default
        ):
            notes.append(
                ("changed default", f"{name}: {parameter.default} -> {other.default}")
            )
    if rejected:
        notes.append(("rejected call", rejected))
    if routed:
        notes.append(("changed argument binding", routed))
    if forwarded:
        notes.append(("variadic forwarding", forwarded))
    return notes or [("compatible signature change", f"{old} -> {new}")]


def shape_changes(old, new):
    if "unavailable" in old:
        return [("unavailable reference", old["unavailable"])]
    if "unavailable" in new:
        return [("unavailable candidate", new["unavailable"])]
    reasons = []
    old_kind, new_kind = old.get("kind"), new.get("kind")
    if old_kind != new_kind:
        reasons.append(("changed binding", f"{old_kind} -> {new_kind}"))
    if old.get("execution") != new.get("execution"):
        reasons.append(
            ("changed execution", f"{old.get('execution')} -> {new.get('execution')}")
        )
    if "signature" in old or "signature" in new:
        a, b = old.get("signature", {}), new.get("signature", {})
        if "parameters" not in a or "parameters" not in b:
            reasons.append(
                (
                    "unverifiable signature",
                    str(a.get("uninspectable") or b.get("uninspectable") or "missing"),
                )
            )
        elif a != b or old_kind != new_kind:
            old_sig, new_sig = signature(a), signature(b)
            if old_kind in ("classmethod", "staticmethod", "method") and new_kind in (
                "classmethod",
                "staticmethod",
                "method",
            ):
                class_pair = (
                    bound(old_sig) if old_kind == "classmethod" else old_sig,
                    bound(new_sig) if new_kind == "classmethod" else new_sig,
                )
                instance_pair = (
                    old_sig if old_kind == "staticmethod" else bound(old_sig),
                    new_sig if new_kind == "staticmethod" else bound(new_sig),
                )
                pairs = [("via class", class_pair)]
                if instance_pair != class_pair:
                    pairs.append(("via instance", instance_pair))
                for label, pair in pairs:
                    reasons.extend(
                        (kind, f"{label}: {detail}")
                        for kind, detail in compare_signatures(*pair)
                    )
                if not reasons and old_sig != new_sig:
                    reasons.append(
                        (
                            "compatible signature change",
                            f"descriptor {old_sig} -> {new_sig}",
                        )
                    )
            else:
                reasons.extend(compare_signatures(old_sig, new_sig))
    for field in ("handler", "get", "set", "delete"):
        if field in old:
            if field not in new:
                reasons.append(("missing accessor or handler", field))
            else:
                reasons.extend(
                    (kind, f"{field}: {detail}")
                    for kind, detail in shape_changes(old[field], new[field])
                )
        elif field in new:
            reasons.append(("additional accessor", field))
    if not reasons and old != new:
        reasons.append(
            (
                "compatible signature change",
                "metadata differs; accepted binding is unchanged",
            )
        )
    return reasons
