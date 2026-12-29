"""Typed Python environment variable access and canonical boolean env-flag parsing.

Every `EnvKey` member declared here is registered in `docs/env.json`
(`ENV-03..06`, `talos-hq/clud#3613`).
"""

from __future__ import annotations

import os
from collections.abc import Iterable, Mapping, MutableMapping
from enum import Enum

_ON_SPELLINGS = frozenset({"1", "true", "yes", "on"})
_OFF_SPELLINGS = frozenset({"", "0", "false", "no", "off"})


class EnvKey(Enum):
    """Registered environment variables used by talos-vox Python scripts."""

    HOMEBREW_NO_ANALYTICS = "HOMEBREW_NO_ANALYTICS"
    HOMEBREW_NO_AUTO_UPDATE = "HOMEBREW_NO_AUTO_UPDATE"


def get(key: EnvKey, default: str | None = None) -> str | None:
    """Return the value of `key`, or `default` when unset."""
    return os.environ.get(key.value, default)


def get_str(key: EnvKey, default: str = "") -> str:
    """Return the value of `key` as a string, or `default` when unset."""
    value = os.environ.get(key.value)
    return default if value is None else value


def require(key: EnvKey) -> str:
    """Return the value of `key`, raising `KeyError` when unset."""
    return os.environ[key.value]


def parse_flag(value: str | None) -> bool | None:
    """Parse a canonical boolean env-flag string.

    Returns ``True`` for ``1``/``true``/``yes``/``on``, ``False`` for
    ``""``/``0``/``false``/``no``/``off`` (case-insensitive, trimmed), or
    ``None`` when unset or unrecognized.
    """
    if value is None:
        return None
    normalized = value.strip().lower()
    if normalized in _ON_SPELLINGS:
        return True
    if normalized in _OFF_SPELLINGS:
        return False
    return None


def is_on_value(value: str | None) -> bool:
    """True when `value` spells a canonical truthy flag."""
    return parse_flag(value) is True


def is_off_value(value: str | None) -> bool:
    """True when `value` spells a canonical falsy flag."""
    return parse_flag(value) is False


def flag(key: EnvKey) -> bool:
    """Evaluate a default-off boolean environment switch."""
    return is_on_value(get(key))


def snapshot() -> dict[str, str]:
    """Return a detached copy of the current process environment."""
    return dict(os.environ)


def child_env(
    updates: Mapping[EnvKey, str] | None = None,
    *,
    remove: Iterable[EnvKey] = (),
    extra: Mapping[str, str] | None = None,
    base: Mapping[str, str] | None = None,
) -> dict[str, str]:
    """Build a child-process environment dictionary from typed keys."""
    result = dict(os.environ if base is None else base)
    for key in remove:
        result.pop(key.value, None)
    if updates is not None:
        for key, value in updates.items():
            result[key.value] = value
    if extra is not None:
        result.update(extra)
    return result


def pop_key(
    key: EnvKey, target: MutableMapping[str, str] | None = None
) -> MutableMapping[str, str]:
    """Remove `key` from `target` (or `os.environ` when `target` is None)."""
    mapping: MutableMapping[str, str] = os.environ if target is None else target
    mapping.pop(key.value, None)
    return mapping
