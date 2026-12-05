"""Collect the licence texts of everything in the seed and the kernel from
their pinned upstream sources, for shipping with the binaries (MIT, BSD and
Apache licences need their notices next to binary copies; the GPL's text
too). Claude Code is left out: it's never shipped.

  host/licenses.py OUTDIR    OUTDIR/<package>/<licence files>, plus README

The sources come from build/dl (where seed/build.sh, host/build-kernel.sh
and seed/fetch.sh put them), each checked against its pinned SHA-256 first.
"""
import hashlib, os, re, sys, tarfile

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
DL_DIRS = [os.path.join(ROOT, "build", "dl")] + [d for d in os.environ.get("ASTA_DL_DIRS", "").split(":") if d]
NOT_SHIPPED = {"claude"}
# Licence files: at the top of the source tree (or one folder down), and
# the licence folders some projects keep (Linux, util-linux).
NAMES = re.compile(r"^(?:[^/]+/)?(?:COPYING|COPYRIGHT|LICEN[CS]E|NOTICE|UNLICENSE|Artistic|Copying)[^/]*$", re.I)
FOLDERS = re.compile(r"^[^/]+/(?:LICENSES/(?:preferred|exceptions)|Documentation/licenses)/[^/]+$")


def pinned():
    """(package, file, sha256) for the seed's sources and the kernel."""
    sums = {}
    for line in open(os.path.join(ROOT, "seed", "sources.sha256")):
        parts = line.split()
        if len(parts) == 2:
            sums[parts[1]] = parts[0]
    out = []
    for line in open(os.path.join(ROOT, "seed", "sources.txt")):
        parts = line.split()
        if len(parts) >= 3 and not parts[0].startswith("#") and parts[0] not in NOT_SHIPPED and not parts[0].startswith("bash53-"):
            out.append((parts[0], parts[2], sums.get(parts[2])))
    env = dict(l.strip().split("=", 1) for l in open(os.path.join(ROOT, "src", "boot", "versions.env")) if "=" in l and not l.startswith("#"))
    out.append(("linux", f"linux-{env['KERNEL_VERSION']}.tar.xz", env["KERNEL_SHA256"]))
    return out


def find(file):
    for d in DL_DIRS:
        p = os.path.join(d, file)
        if os.path.isfile(p):
            return p
    return None


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def main(out):
    missing, bad = [], []
    os.makedirs(out, exist_ok=True)
    index = []
    for package, file, digest in pinned():
        path = find(file)
        if not path:
            missing.append(file)
            continue
        if digest and sha256(path) != digest:
            bad.append(file)
            continue
        dest = os.path.join(out, package)
        os.makedirs(dest, exist_ok=True)
        got = []
        if tarfile.is_tarfile(path):
            with tarfile.open(path) as t:
                for m in t:
                    if m.isfile() and (NAMES.match(m.name) or FOLDERS.match(m.name)) and m.size < 1 << 20:
                        name = re.sub(r"^[^/]+/", "", m.name) if "/" in m.name else m.name
                        target = os.path.join(dest, name.replace("/", "_"))
                        with t.extractfile(m) as src, open(target, "wb") as dst:
                            dst.write(src.read())
                        os.chmod(target, 0o644)
                        got.append(name)
        else:
            # A single file (the CA bundle): its own header carries its licence.
            with open(path, "rb") as src:
                head = b"".join(src.readline() for _ in range(40))
            with open(os.path.join(dest, "HEADER"), "wb") as dst:
                dst.write(head)
            got.append("HEADER")
        index.append(f"{package:12} {file}: {', '.join(sorted(got)) or 'no licence file in the source; see THIRD_PARTY.md'}")
    if missing or bad:
        sys.exit("host/licenses.py: " + "; ".join(
            ([f"not in build/dl: {', '.join(missing)} (seed/fetch.sh downloads them)"] if missing else []) +
            ([f"hash mismatch: {', '.join(bad)}"] if bad else [])))
    with open(os.path.join(out, "README"), "w") as f:
        f.write("Licences of the software in Asta's seed (/usr) and kernel, taken from each\n"
                "project's pinned source. Asta's own licence (MIT), and those of the programs\n"
                "in the boot image, are in /asta/licenses. Every component and its licence:\n"
                "THIRD_PARTY.md in Asta's source.\n\n" + "\n".join(index) + "\n")
    print(f"== {out}: licence texts of {len(index)} packages")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("usage: host/licenses.py OUTDIR")
    main(sys.argv[1])
