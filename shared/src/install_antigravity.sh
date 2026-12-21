set -euo pipefail
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
python3 -m pip download --only-binary=:all: --no-deps -d "$tmp" google-antigravity
python3 - "$tmp" <<'PY'
from pathlib import Path
from tempfile import TemporaryDirectory
from zipfile import ZipFile
import sys

wheel, = Path(sys.argv[1]).glob("*.whl")
local = Path.home() / ".local"
packages = local / "share/agent-portal/antigravity"
packages.mkdir(parents=True, exist_ok=True)
package = packages / wheel.stem
binary = Path("google/antigravity/bin/localharness")
with TemporaryDirectory(dir=packages) as staging, ZipFile(wheel) as archive:
    stage = Path(staging) / "package"
    metadata, = (n for n in archive.namelist() if n.endswith(".dist-info/METADATA"))
    archive.extract(metadata, stage)
    archive.extract(str(binary), stage)
    (stage / binary).chmod(0o755)
    if not package.exists():
        try:
            stage.rename(package)
        except OSError:
            if not (package / binary).is_file():
                raise
bindir = local / "bin"
bindir.mkdir(parents=True, exist_ok=True)
with TemporaryDirectory(dir=bindir) as staging:
    link = Path(staging) / "localharness"
    link.symlink_to(package / binary)
    link.replace(bindir / "localharness")
PY
