# Shared runtime flag reader for materialized guards.
def feature_flag_disabled(flag_name):
    """Return True only when BOSS_FEATURE_FLAGS_PATH explicitly sets the flag false."""
    path = os.environ.get("BOSS_FEATURE_FLAGS_PATH")
    if not path:
        return False
    try:
        with open(path, "rb") as handle:
            raw = handle.read()
    except FileNotFoundError:
        return False
    except OSError:
        # Fail closed (default ON) when the flags file cannot be read.
        return False
    try:
        import tomllib
        data = tomllib.loads(raw.decode("utf-8"))
        return data.get(flag_name) is False
    except ImportError:
        pass
    except Exception:
        return False
    try:
        text = raw.decode("utf-8")
    except Exception:
        return False
    for line in text.splitlines():
        stripped = line.split("#", 1)[0].strip()
        if not stripped or "=" not in stripped:
            continue
        key, value = stripped.split("=", 1)
        key = key.strip().strip('"').strip("'")
        if key == flag_name:
            return value.strip().lower() == "false"
    return False

