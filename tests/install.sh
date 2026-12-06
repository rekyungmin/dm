#!/bin/sh
set -eu

repo=$(CDPATH='' cd -- "$(dirname "$0")/.." && pwd)
work=$(mktemp -d "${TMPDIR:-/tmp}/dm-install-test.XXXXXXXX")
work=$(cd "$work" && pwd -P)
trap 'rm -rf "$work"' EXIT
fixture_home="$work/home"
config="$work/claude"
skill="$work/skill"
bin="$work/bin with 'quote"
settings="$work/real settings.json"
data="$work/share"
mkdir -p "$config" "$skill" "$bin" "$fixture_home"
echo '---' > "$skill/SKILL.md"
ln -s "$settings" "$config/settings.json"

python3 - "$settings" "$bin" <<'PY'
import json
import shlex
import sys
from pathlib import Path

settings, binary = map(Path, sys.argv[1:])
def group(name):
    command = shlex.join([str(binary / name), "connect", "--hook"])
    return {"hooks": [{"type": "command", "command": command}]}

old = group("session-mail")
custom = {"matcher": "compact", **old}
settings.write_text(json.dumps({
    "language": "korean",
    "hooks": {"Stop": [{"hooks": []}], "SessionStart": [custom, old, group("dm"), old]},
}))
settings.chmod(0o600)
PY

run_installer() {
    env HOME="$fixture_home" XDG_DATA_HOME="$data" CLAUDE_CONFIG_DIR="$config" CODEX_HOME="$fixture_home/.codex" \
        CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" \
        "${DM_INSTALL_TEST_DRIVER:-$repo/scripts/install.sh}" "$@"
}

run_installer --bin-dir "$bin" --skill-dir "$skill"
"$bin/dm" --version
"$bin/session-mail" --version
test -L "$config/settings.json"
python3 - "$fixture_home/.codex/hooks.json" "$bin/dm" <<'PY'
import json
import shlex
import sys
from pathlib import Path

definition, = json.loads(Path(sys.argv[1]).read_text())["hooks"]["SessionStart"]
handler, = definition["hooks"]
assert shlex.split(handler["command"]) == [sys.argv[2], "connect", "--codex-hook"]
PY
test "$(readlink "$bin/session-mail")" = dm
test "$(readlink "$config/skills/dm")" = "$(CDPATH='' cd "$skill" && pwd -P)"
test "$(readlink "$fixture_home/.agents/skills/dm")" = "$(readlink "$config/skills/dm")"

python3 - "$settings" "$bin" "$work/settings-stat" <<'PY'
import json
import shlex
import stat
import sys
from pathlib import Path

settings, binary, saved = map(Path, sys.argv[1:])
doc = json.loads(settings.read_text())
custom, managed = doc["hooks"]["SessionStart"]
assert doc["language"] == "korean" and doc["hooks"]["Stop"] == [{"hooks": []}]
assert custom["matcher"] == "compact"
assert shlex.split(custom["hooks"][0]["command"]) == [str(binary / "session-mail"), "connect", "--hook"]
assert shlex.split(managed["hooks"][0]["command"]) == [str(binary / "dm"), "connect", "--hook"]
info = settings.stat()
assert stat.S_IMODE(info.st_mode) == 0o600
saved.write_text(str((info.st_ino, info.st_mtime_ns)))
PY

run_installer --bin-dir "$bin" --skill-dir "$skill"
python3 - "$settings" "$work/settings-stat" <<'PY'
import sys
from pathlib import Path
settings, saved = map(Path, sys.argv[1:])
info = settings.stat()
assert saved.read_text() == str((info.st_ino, info.st_mtime_ns))
PY

python3 - "$data/dm" "$work/older-release" <<'PY'
import hashlib
import sys
from pathlib import Path
install, record = map(Path, sys.argv[1:])
payload = b"previous managed build"
relative = Path("releases") / hashlib.sha256(payload).hexdigest()
older = install / relative
older.write_bytes(payload)
older.chmod(0o755)
link = install / "old-current"
link.symlink_to(relative)
link.replace(install / "current")
record.write_text(str(older))
PY

run_installer --bin-dir "$bin" --skill-dir "$skill" &
first=$!
run_installer --bin-dir "$bin" --skill-dir "$skill" &
second=$!
wait "$first"
wait "$second"
test ! -e "$(cat "$work/older-release")"
"$bin/dm" --version

other_bin="$work/second install"
(cd "$work" && run_installer --bin-dir 'second install' --cli-only)
python3 - "$settings" "$other_bin" <<'PY'
import json
import shlex
import sys
from pathlib import Path
settings, binary = map(Path, sys.argv[1:])
custom, managed = json.loads(settings.read_text())["hooks"]["SessionStart"]
assert custom["matcher"] == "compact"
path, *args = shlex.split(managed["hooks"][0]["command"])
assert Path(path).samefile(binary / "dm") and args == ["connect", "--hook"]
PY

conflict="$work/conflict"
mkdir "$conflict"
echo 'unrelated executable' > "$conflict/session-mail"
if run_installer --bin-dir "$conflict" --cli-only > "$work/refused.txt" 2>&1; then
    echo 'Installer overwrote an unrelated executable' >&2
    exit 1
fi
grep -F "$conflict/session-mail" "$work/refused.txt" > /dev/null
test "$(cat "$conflict/session-mail")" = 'unrelated executable'
test ! -L "$conflict/dm"

fresh="$work/fresh"
config="$fresh/claude"
data="$fresh/data"
fixture_home="$fresh/home"
run_installer --cli-only --no-hook
test -x "$fixture_home/.local/bin/dm"
test ! -e "$fixture_home/.agents/skills/dm"
test ! -e "$config/settings.json"
test ! -e "$fixture_home/.codex/hooks.json"
test ! -e "$fixture_home/.local/state"
run_installer
test -f "$fixture_home/.agents/skills/dm/SKILL.md"
test -x "$config/skills/dm/scripts/run-dm"
rm "$fixture_home/.agents/skills/dm"
mkdir "$fixture_home/.agents/skills/dm"
echo 'installed by a skill manager' > "$fixture_home/.agents/skills/dm/SKILL.md"
run_installer
test "$(cat "$fixture_home/.agents/skills/dm/SKILL.md")" = 'installed by a skill manager'
echo "Installer tests passed."
