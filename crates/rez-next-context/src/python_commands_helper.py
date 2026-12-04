"""Evaluate a package.py `commands()` block and report env operations as JSON.

Called by rez-next as:  python python_commands_helper.py <request.json>

request.json = {"source_path": "...", "root": "...", "name": "...", "version": "..."}

The payload is a single stdout line prefixed with SENTINEL; anything the package
prints (studio packages do print debug lines) stays on stdout as well, so the reader
must scan for the sentinel instead of trusting the last line.
"""

import json
import os
import sys

SENTINEL = "##REZ_NEXT_ENV##"


class _PathVar:
    """`env.PATH.append(...)` / `env.X.unset()` proxy (rez exposes path-like objects)."""

    __slots__ = ("_env", "_key")

    def __init__(self, env, key):
        object.__setattr__(self, "_env", env)
        object.__setattr__(self, "_key", key)

    def append(self, value):
        self._env._record("append", self._key, str(value))

    def prepend(self, value):
        self._env._record("prepend", self._key, str(value))

    def unset(self):
        self._env._record("unset", self._key)

    def set(self, value):
        self._env._record("set", self._key, str(value))

    def __str__(self):
        return os.environ.get(self._key, "")

    def __repr__(self):
        return str(self)

    def __bool__(self):
        return bool(os.environ.get(self._key))


class _Env:
    """Stand-in for rez's `env` object: records operations instead of applying them."""

    def __init__(self, ops):
        object.__setattr__(self, "_ops", ops)

    def _record(self, op, key, value=None):
        item = {"op": op, "name": key}
        if value is not None:
            item["value"] = value
        self._ops.append(item)

    def setenv(self, key, value):
        self._record("set", key, str(value))

    def unsetenv(self, key):
        self._record("unset", key)

    def prepend_path(self, key, value):
        self._record("prepend", key, str(value))

    def append_path(self, key, value):
        self._record("append", key, str(value))

    def setenv_if_empty(self, key, value):
        self._record("set_if_empty", key, str(value))

    def getenv(self, key, default=None):
        return os.environ.get(key, default)

    @property
    def get(self):
        return self.getenv

    def __setattr__(self, key, value):
        self.setenv(key, value)

    def __getattr__(self, key):
        return _PathVar(self, key)


def main():
    with open(sys.argv[1], encoding="utf-8") as handle:
        request = json.load(handle)

    with open(request["source_path"], encoding="utf-8") as handle:
        source = handle.read()

    ops = []
    env = _Env(ops)

    def alias(name, value):
        ops.append({"op": "alias", "name": name, "value": str(value)})

    def info(message):
        sys.stderr.write(str(message) + "\n")

    def error(message):
        raise RuntimeError(str(message))

    def _ignored(_arg=None):
        return None

    # rex builtins a studio `commands()` body can call (rez rex.py bindings). The body is
    # executed as *Python* here, so these have to exist as plain functions: without them
    # `deploy = (getenv("Lugwit_deploy") or "")` raises NameError and the whole package
    # fails to load (measured on l_notepad_server, 2026-11-16).
    def getenv(key):
        if key in os.environ:
            return os.environ[key]
        raise KeyError("environment variable '%s' is not set" % key)

    def defined(key):
        return key in os.environ

    def undefined(key):
        return key not in os.environ

    def expandvars(value):
        return os.path.expanduser(os.path.expandvars(str(value)))

    def expanduser(value):
        return os.path.expanduser(str(value))

    def intersects(*_args, **_kwargs):
        return True

    version = request.get("version") or ""

    class _This:
        name = request["name"]
        root = request["root"]
        base = request["root"]

    # Class bodies cannot see enclosing locals, so `version` is attached afterwards.
    _This.version = version

    namespace = {
        "env": env,
        "alias": alias,
        "info": info,
        "error": error,
        "command": _ignored,
        "source": _ignored,
        "this": _This(),
        "os": os,
        "sys": sys,
        "getenv": getenv,
        "defined": defined,
        "undefined": undefined,
        "expandvars": expandvars,
        "expanduser": expanduser,
        "intersects": intersects,
    }

    exec(compile(source, request["source_path"], "exec"), namespace)
    namespace["commands"]()

    def expand(value):
        return (
            value.replace("{root}", request["root"])
            .replace("{version}", version)
            .replace("{name}", request["name"])
        )

    for op in ops:
        if "value" in op:
            op["value"] = expand(op["value"])

    sys.stdout.write(SENTINEL + json.dumps(ops) + "\n")
    sys.stdout.flush()


if __name__ == "__main__":
    main()
