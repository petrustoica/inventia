import sys, json, types, io, traceback
_real_stdout = sys.stdout
_req = json.loads(sys.stdin.buffer.read().decode("utf-8"))
_captured = io.StringIO()
_env = {"ok": False, "result": None, "stdout": "", "error": None}
try:
    for _name, _src in _req["modules"]:
        _m = types.ModuleType(_name)
        _m.__file__ = "<%s>" % _name
        sys.modules[_name] = _m
        exec(compile(_src, "<%s>" % _name, "exec"), _m.__dict__)
    import inventia_fs as _ifs
    _ifs._begin(_req["params"])
    _g = {"__name__": "__main__", "__builtins__": __builtins__, "params": dict(_req["params"])}
    for _k, _v in _req["params"].items():
        if _k.isidentifier():
            _g[_k] = _v
    sys.stdout = _captured
    try:
        exec(compile(_req["script"], "<custom_script>", "exec"), _g)
    finally:
        sys.stdout = _real_stdout
    _env["ok"] = True
    _env["result"] = _ifs._result()
except BaseException as _e:
    sys.stdout = _real_stdout
    _tb = traceback.extract_tb(_e.__traceback__)
    _line = None
    for _fr in _tb:
        if _fr.filename == "<custom_script>":
            _line = _fr.lineno
    _env["error"] = {
        "type": type(_e).__name__,
        "message": str(_e),
        "line": _line,
        "traceback": "".join(traceback.format_exception(type(_e), _e, _e.__traceback__))[-4000:],
    }
_env["stdout"] = _captured.getvalue()[-20000:]
_real_stdout.write("\n@@INVENTIA_RESULT@@" + json.dumps(_env) + "\n")
_real_stdout.flush()
