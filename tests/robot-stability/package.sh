#!/usr/bin/env bash
# Consume only two public, pristine artifacts from the measured x86 builder.
# No guest code is cross-compiled in this job.
set -euo pipefail
umask 077
test "$#" = 1 && test "$1" = simulation
test "$GITHUB_REPOSITORY" = dekayrekords-oss/AIOS
test "$GITHUB_EVENT_NAME" = workflow_dispatch
test "$RUNNER_OS" = Linux && test "$RUNNER_ARCH" = ARM64
test "$(uname -m)" = aarch64 && test "$(id -u)" != 0
test "$PWD" = "$GITHUB_WORKSPACE" && test "$(git rev-parse HEAD)" = "$SOURCE_SHA"
git diff --exit-code --quiet HEAD --
echo "1490b99122ff8f1c4d9d00f49208b7658433b2ab92875ce6c422f22438146c20  tests/robot-stability/inputs.sha256" | sha256sum --check
work=$(mktemp -d "$RUNNER_TEMP/aios-host.XXXXXXXX")
mkdir -p "$work/revision-f/source" "$work/output"
git archive "$SOURCE_SHA" -- . ':!tests/robot-stability' | tar -xf - -C "$work/revision-f/source"
cp -R tests/robot-stability/. "$work/"
cd "$work"
test "$(wc -l < inputs.sha256)" = 752
sha256sum --quiet --check inputs.sha256
echo '752 inputs verified before simulation'
/usr/bin/python3 -I -B - <<'PY'
import hashlib
import os
from pathlib import Path
import stat

def sha(b):
    return hashlib.sha256(b).hexdigest()

def install(p, value, pin):
    assert p.resolve() == p.absolute() and sha(value) == pin
    with p.open('xb') as f:
        f.write(value)
        f.flush()
        os.fsync(f.fileno())
    assert sha(p.read_bytes()) == pin and stat.S_IMODE(p.stat().st_mode) == 0o600
    print("IMPORTED", p.name, len(value), pin)

work=Path.cwd()
parent=Path(os.environ['RUNNER_TEMP'])
assert work.parent == parent and parent.is_absolute() and parent.name.startswith("virtual-")
incoming=parent.parent/"verified-media"
assert incoming.resolve() == incoming and incoming.is_dir() and incoming.stat().st_uid == os.getuid()
pins={'base.img': [50331648, 'e361c43a598aaff88cb9a46d3f69a9610c9d97c179d2f2f97dbb22d9397b7fdc'], 'from-fat.efi': [4404736, '0cdd2a36dd180fb3d45640d7001fa0b5caa662f8687df3dcad4d03deeb0df992']}
assert {p.name for p in incoming.iterdir()} == pins.keys() == {"base.img", "from-fat.efi"}
out=work/"output"
for name, (size,pin) in pins.items():
    p=incoming/name
    s=p.lstat()
    assert p.resolve() == p and stat.S_ISREG(s.st_mode) and s.st_uid == os.getuid() and s.st_nlink == 1 and s.st_size == size
    install(out/name,p.read_bytes(),pin)

efi=(out/'from-fat.efi').read_bytes()
# The upstream builder already used cmp against its Cargo output. This
# additional path lets the unchanged monitor check the exported hash.
binary=out/'cargo/x86_64-unknown-uefi/release/aios-kernel.efi'
binary.parent.mkdir(parents=True)
install(binary,efi,pins['from-fat.efi'][1])
parts={'kernel/src/desktop/vision_views.bin': [3300280, 614400, '36821baa22d6703dcd767115db2fb49227bd3ae4fca9a3009b9abb8bce728159'], 'user/shared/vision_model.bin': [2430723, 24288, 'bb99415fb608103f26834c74dd506599360e7a2540cd64843f762077a14da92a']}
for name,(offset,length,pin) in parts.items():
    fragment=efi[offset:offset+length]
    assert len(fragment)==length and efi.count(fragment)==1
    install(work/'revision-f/source'/name,fragment,pin)
print("UPSTREAM_BUILDER",52578662995,162689494830,18169777301)
PY
sha256sum --quiet --check inputs.sha256
( set -C; printf '%s\n' "$work" > "$RUNNER_TEMP/location" )
