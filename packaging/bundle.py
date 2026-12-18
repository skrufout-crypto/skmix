"""Build-time only. No Python, Rust or network dependency on the field PC."""
import argparse
import gzip
import hashlib
import json
import os
from collections import defaultdict
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import uuid
import zipfile
from xml.etree import ElementTree as ET

ROOT = Path(__file__).resolve().parents[1]
PACK = ROOT / "packaging"
WINDOWS = sys.platform == "win32"
TARGET = "win64" if WINDOWS else "linux64"
PROFILES = ("01_quick_smoke", "02_weak_pc_profile", "03_soak_8h", "04_hardware_sdi_uvc")


def run(*cmd, **kwargs):
    return subprocess.check_output(cmd, cwd=ROOT, text=True, encoding="utf-8", errors="replace", **kwargs)


def require(ok, message):
    if not ok:
        raise SystemExit(message)


def checksum(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def write(path, data):
    path.write_text(data, encoding="utf-8", newline="\n")


def put(source, target):
    require(source.is_file(), f"Missing file: {source}")
    shutil.copyfile(source, target)
    if not WINDOWS:
        target.chmod(0o755 if os.access(source, os.X_OK) else 0o644)


def sample(source, destination):
    # No wildcard imports from user-controlled profiles, logs or secrets.
    def check(value):
        if isinstance(value, dict):
            for key, child in value.items():
                if key.lower() in ("stream_key", "passphrase", "password", "token"):
                    require(not child, f"Refusing a nonempty credential in {source.name}")
                check(child)
        elif isinstance(value, list):
            for child in value:
                check(child)
        elif isinstance(value, str) and "://" in value:
            require(value in {"rtmp://localhost/live", "rtmps://localhost/live"},
                    f"Non-default network address in {source.name}")
    require(not source.is_symlink(), "Profile symlinks are not allowed")
    check(tomllib.loads(source.read_text(encoding="utf-8-sig")))
    put(source, destination / source.name)


def prepare(stage, binary):
    for subdir in ["profiles", "configs", "media", "licenses"]:
        (stage / subdir).mkdir()
    for fps in ("50", "60"):
        sample(ROOT / "configs" / f"default_sports_1080p{fps}.toml", stage / "configs")
    for profile in PROFILES:
        sample(PACK / "profiles" / f"{profile}.toml", stage / "profiles")
    platform = "windows" if WINDOWS else "linux"
    runner = "run_field_test.ps1" if WINDOWS else "run_field_test.sh"
    put(PACK / platform / runner, stage / runner)
    put(ROOT / "docs" / "user_guide.md", stage / "user_guide.md")
    for script in ("compare_quality.ps1", "compare_with_vmix.ps1"):
        put(ROOT / "scripts" / script, stage / script)
    put(ROOT / "docs" / "stream_fps.md", stage / "stream_fps.md")
    put(ROOT / "docs" / "rtmp_wan.md", stage / "rtmp_wan.md")
    if WINDOWS:
        put(binary, stage / "skmix.exe")
        put(PACK / "windows" / "run_rtmp_direct.ps1", stage / "run_rtmp_direct.ps1")
    else:
        (stage / "bin").mkdir()
        put(binary, stage / "bin/skmix")
        (stage / runner).chmod(0o755)
        put(PACK / platform / "skmix.service", stage / "skmix.service")


def rust_licenses(stage, features):
    triple = "x86_64-pc-windows-msvc" if WINDOWS else "x86_64-unknown-linux-gnu"
    rows = run("cargo", "tree", "--locked", "--offline", "-p", "app", "--target", triple,
               "-e", "normal,build", "--no-default-features", "--features", features,
               "--prefix", "none", "-f", "{p}|{l}|{r}", "--color", "never")
    metadata = json.loads(run("cargo", "metadata", "--locked", "--offline", "--format-version", "1",
                              "--filter-platform", triple, "--no-default-features",
                              "--features", ",".join("app/" + f for f in features.split(","))))
    paths = {f"{p['name']} v{p['version']}": Path(p["manifest_path"]).parent
             for p in metadata["packages"]}
    lock = tomllib.loads((ROOT / "Cargo.lock").read_text(encoding="utf-8"))
    crates = {f"{p['name']} v{p['version']}": p["checksum"]
              for p in lock["package"] if "checksum" in p}
    inventory = ["package | SPDX or license file | upstream | registry checksum SHA-256"]
    texts = {}
    seen = set()
    for line in sorted(set(rows.replace(" (*)", "").splitlines())):
        entry, license_id, repo = line.replace(" (proc-macro)", "").split("|")
        if entry not in crates:
            # Local SKMIX crates are not third-party dependencies.
            require(str(ROOT / "crates") in entry, f"Unidentified dependency {entry}")
            continue
        name, version = entry.split(" v")
        files = [p for p in paths[entry].iterdir() if p.is_file() and
                 re.match(r"(?i)^(LICEN[CS]E|COPYING|NOTICE|COPYRIGHT|UNLICENSE)([-._].*)?$", p.name)]
        if not license_id:
            require(files, f"No license or license file for {entry}")
            license_id = ", ".join(sorted(f.name for f in files))
        inventory.append(f"{entry} | {license_id} | {repo or 'https://crates.io/crates/'+name+'/'+version} | {crates[entry]}")
        seen.add(entry)
        for file in sorted(files):
            require(file.stat().st_size < 1_000_000, f"Unexpected license size for {entry}")
            title = entry + " / " + file.name
            texts.setdefault(file.read_text(encoding="utf-8-sig", errors="replace").strip(), []).append(title)
    require(seen, "Empty Rust dependency inventory")
    write(stage / "licenses/rust-packages.txt", "\n".join(inventory) + "\n")
    write(stage / "licenses/rust-licenses.txt",
          "\n\n".join("\n".join(files) + "\n\n" + text for text, files in texts.items()) + "\n")
    return [run("rustc", "-V").strip(), f"Target: {triple}", f"App features: {features}",
            f"Cargo.lock SHA-256: {checksum(ROOT / 'Cargo.lock')}", f"Third-party crates: {len(seen)}"]


def media(stage, env):
    ext = ".exe" if WINDOWS else ""
    expected = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]["package"]["version"]
    actual = run(stage / ("skmix" + ext), "--version", env=env).strip()
    require(actual == f"skmix {expected}", "Refusing a diagnostic or mismatched SKMIX build")
    print(f"Verified release binary: {actual}")
    ffmpeg = stage / ("ffmpeg" + ext)
    ffprobe = stage / ("ffprobe" + ext)
    build = run(ffmpeg, "-version", env=env)
    require("--enable-nonfree" not in build and "--enable-libx264" in build,
            "Expected GPL x264 FFmpeg without --enable-nonfree")
    encoders = run(ffmpeg, "-hide_banner", "-encoders", env=env)
    for codec in ("libx264", "aac"):
        require(re.search(rf"\s{codec}\s", encoders), f"No {codec} encoder in this FFmpeg")
    if WINDOWS:
        for codec in ("h264_nvenc", "h264_qsv"):
            require(re.search(rf"\s{codec}\s", encoders), f"No {codec} encoder in this FFmpeg")
    def generate(*args):
        run(ffmpeg, "-nostdin", "-v", "error", *args, env=env)
    generate("-f", "lavfi", "-i", "smptehdbars=size=1920x1080:rate=1",
             "-frames:v", "1", "-threads", "1", stage / "media/slate.png")
    generate("-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30:duration=4",
             "-f", "lavfi", "-i", "sine=frequency=1000:sample_rate=48000:duration=4",
             "-c:v", "libx264", "-threads", "2", "-preset", "veryfast", "-g", "30",
             "-pix_fmt", "yuv420p", "-c:a", "aac", "-ac", "2", "-movflags", "+faststart",
             stage / "media/loop.mp4")
    codecs = run(ffprobe, "-v", "error", "-show_entries", "stream=codec_name", "-of", "csv=p=0",
                 stage / "media/loop.mp4", env=env).splitlines()
    require(sorted(codecs) == ["aac", "h264"], "Invalid generated MP4 fixture")
    # Use a writable temporary working directory so startup checks cannot add logs to the archive.
    with tempfile.TemporaryDirectory() as work:
        for config in sorted([*(stage / "configs").glob("*.toml"), *(stage / "profiles").glob("*.toml")]):
            subprocess.run([stage / ("skmix" + ext), "--validate-config", config], cwd=work, env=env, check=True)
    return [build.strip()]


def windows(stage, args):
    ff = Path(os.environ["FFMPEG_DIR"])
    files = ("ffmpeg.exe", "ffprobe.exe", "avcodec-62.dll", "avdevice-62.dll",
             "avfilter-11.dll", "avformat-62.dll", "avutil-60.dll", "swresample-6.dll", "swscale-9.dll")
    for filename in files:
        put(ff / "bin" / filename, stage / filename)
    put(ff / "LICENSE", stage / "licenses/ffmpeg-gpl.txt")
    put(ff / "README.txt", stage / "licenses/ffmpeg-build.txt")
    for name in ("vcruntime140.dll", "vcruntime140_1.dll", "msvcp140.dll"):
        put(args.crt / name, stage / name)
    native = [f"Microsoft Visual C++ x64 Release CRT / {args.crt.parents[1].name}"]
    if "srt" in args.features.split(","):
        sdk = Path(os.environ["SRT_DIR"])
        # The pinned MSVC SDK links these libraries statically. Never copy .lib files.
        put(sdk / "LICENSE.txt", stage / "licenses/srt-mpl.txt")
        for library in ("srt", "libssl", "libcrypto"):
            lib = sdk / f"lib/Release-x64/{library}.lib"
            native.append(f"{lib.name} (static) SHA-256 {checksum(lib)}")
        version = (sdk / "include/srt/version.h").read_text(encoding="utf-8")
        native.append(re.search(r'#define SRT_VERSION_STRING "(.*?)"', version).group(1) + " (Haivision SRT)")
        ssl = (sdk / "lib/Release-x64/libcrypto.lib").read_bytes()
        release = re.search(rb"OpenSSL [\d.]+ \d+ \w+ \d{4}", ssl)
        require(release, "Cannot identify OpenSSL in the static SRT build")
        native.append(release.group().decode("ascii") + " / Apache-2.0")
    if "aja-ntv2" in args.features.split(","):
        sdk = Path(os.environ["AJA_NTV2_SDK_DIR"])
        source = args.aja_license or sdk.parent / "src/LICENSE"
        require("AJA Video Systems" in source.read_text(encoding="utf-8"), "Missing libajantv2 notice")
        put(source, stage / "licenses/aja-mit.txt")
        header = next(sdk.rglob("ntv2version.h")).read_text(encoding="utf-8")
        version = ".".join(re.search(rf"#define\s+AJA_NTV2_SDK_VERSION_{key}\s+(\d+)", header).group(1)
                           for key in ["MAJOR", "MINOR", "POINT"])
        native.append(f"libajantv2 {version} (static) / MIT")
    write(stage / "licenses/native-packages.txt", "\n".join(native) + "\n")
    root = os.environ["SystemRoot"]
    return dict(os.environ, PATH=os.pathsep.join([str(stage), root + r"\System32", root]))


def linux_licenses(stage, binaries):
    """Match actual shared-object files to distribution source versions and copyright texts."""
    info = {}
    packages = run("dpkg-query", "-W", "-f",
                   r"${binary:Package}\t${Version}\t${source:Package}\t${source:Version}\n")
    for entry in packages.splitlines():
        package, version, source, rev = entry.split("\t")
        info[package] = (version, source, rev)
    owners = {}
    # Some BLAS/LAPACK sonames are update-alternatives links with no direct
    # package owner. Match the real library against dpkg's shipped file.
    targets = defaultdict(list)
    for name, actual in binaries.items():
        targets[actual.resolve().name].append(name)
    for manifest in sorted(Path("/var/lib/dpkg/info").glob("*.list")):
        pkg = manifest.stem
        if pkg not in info:
            continue
        for line in manifest.read_text(errors="replace").splitlines():
            base = line.rsplit("/", 1)[-1]
            if base in targets:
                path = Path(line)
                for name in targets[base]:
                    if path.is_file() and path.samefile(binaries[name]):
                        owners[name] = pkg
    missing = set(binaries) - set(owners)
    require(not missing, f"Native libraries must come from distro packages, unknown files: {missing}")
    release = Path("/etc/os-release").read_text()
    ubuntu = re.search(r'^ID="?ubuntu"?$', release, re.M)
    write(stage / "licenses/os-release.txt", release)
    index = ["ELF | package | version | source | source version | source location"]
    for name, pkg in sorted(owners.items()):
        version, source, rev = info[pkg]
        url = (f"https://launchpad.net/ubuntu/+source/{source}/{rev}" if ubuntu else
               f"https://sources.debian.org/src/{source}/{rev}/")
        index.append(" | ".join([name, pkg, version, source, rev, url]))
        base = pkg.split(":")[0]
        put(Path("/usr/share/doc") / base / "copyright", stage / f"licenses/{base}.txt")
    for notice in Path("/usr/share/common-licenses").iterdir():
        if notice.is_file() and not notice.is_symlink():
            put(notice, stage / f"licenses/{notice.name}.txt")
    write(stage / "licenses/native-packages.txt", "\n".join(index) + "\n")


def linux(stage, args):
    lib = stage / "lib"
    lib.mkdir()
    # Do not export the builder's LD_LIBRARY_PATH or pick up custom SDK files via /usr/local.
    env = {k: v for k, v in os.environ.items() if not k.startswith("LD_")}
    env["LC_ALL"] = "C"
    programs = {"skmix": args.binary, "ffmpeg": Path("/usr/bin/ffmpeg"), "ffprobe": Path("/usr/bin/ffprobe")}
    deps = {name: path for name, path in programs.items() if name != "skmix"}
    for name, path in programs.items():
        if name != "skmix":
            put(path, stage / "bin" / name)
        dispatch = (PACK / "linux/launch.sh").read_text(encoding="utf-8")
        write(stage / name, dispatch)
        (stage / name).chmod(0o755)
        (stage / "bin" / name).chmod(0o755)
        linked = run("ldd", path, env=env)
        require("not found" not in linked, "Missing linked library for " + name)
        for soname, source in re.findall(r"^\s+(\S+) => (/\S+) \(", linked, re.M):
            if re.match(r"^lib(c|m|pthread|resolv|dl|rt|util|anl|mvec)\.so\.", soname):
                continue
            require(not re.search(r"^lib(ndi\.so|aja(ntv2)?|decklink|nvidia|cuda\.so|amfrt)", soname, re.I),
                    f"Driver or vendor runtime cannot be bundled: {soname}")
            require(Path(soname).name == soname and Path(source).name == soname, "Invalid native dependency")
            if soname in deps:
                require(deps[soname].samefile(source), f"Conflicting libraries for {soname}")
            deps[soname] = Path(source)
            if not (lib / soname).exists():
                put(Path(source), lib / soname)
    linux_licenses(stage, deps)
    # Check that all non-glibc imports now resolve inside the portable directory.
    for name in programs:
        linked = run("ldd", stage / "bin" / name, env=dict(env, LD_LIBRARY_PATH=str(lib)))
        require("not found" not in linked, "Unresolved runtime library for " + name)
        for soname, resolved in re.findall(r"^\s+(\S+) => (/.+?) \(", linked, re.M):
            if soname in deps:
                require((lib / soname).samefile(resolved), f"Host dependency overrides {soname}")
    return env


def files(stage):
    return [p for p in sorted(stage.rglob("*")) if p.is_file()]


def relative(file, stage):
    return file.relative_to(stage).as_posix()


def wix(stage, work, destination, tools):
    """Generate a component per file. MSI removes only installed files on uninstall."""
    def ident(prefix, path):
        return prefix + hashlib.sha256(relative(path, stage).encode()).hexdigest()[:32]
    ns = "http://schemas.microsoft.com/wix/2006/wi"
    fragment = ET.Element("Wix", xmlns=ns)
    parent = ET.SubElement(fragment, "Fragment")
    dirs = {stage: ET.SubElement(parent, "DirectoryRef", Id="INSTALLFOLDER")}
    group = ET.SubElement(parent, "ComponentGroup", Id="Payload")
    for path in sorted(stage.rglob("*")):
        if path.is_dir():
            dirs[path] = ET.SubElement(dirs[path.parent], "Directory", Id=ident("D", path), Name=path.name)
        else:
            cid = ident("C", path)
            component = ET.SubElement(dirs[path.parent], "Component", Id=cid, Guid="*", Win64="yes")
            tag = "AppLauncher" if path == stage / "skmix.exe" else ident("F", path)
            file = ET.SubElement(component, "File", Id=tag, Source=str(path), KeyPath="yes")
            if tag == "AppLauncher":
                ET.SubElement(file, "Shortcut", Id="Launch", Directory="ProgramMenuFolder",
                              Name="SKMIX", WorkingDirectory="INSTALLFOLDER", Advertise="yes",
                              Description="Открыть пульт SKMIX")
            ET.SubElement(group, "ComponentRef", Id=cid)
    ET.ElementTree(fragment).write(work / "payload.wxs", encoding="utf-8", xml_declaration=True)
    metadata = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    version = metadata["workspace"]["package"]["version"]
    product_id = uuid.uuid5(uuid.NAMESPACE_URL, f"https://github.com/skrufout-crypto/skmix/msi/{version}")
    subprocess.run([tools / "candle.exe", "-nologo", "-arch", "x64", "-dVersion=" + version,
                    "-dProductId=" + str(product_id),
                    PACK / "windows/installer.wxs", "payload.wxs"], cwd=work, check=True)
    path = destination / "skmix-setup-win64.msi"
    subprocess.run([tools / "light.exe", "-nologo", "-spdb", "-ext", tools / "WixUIExtension.dll",
                    "-cultures:ru-ru", "-out", path,
                    "installer.wixobj", "payload.wixobj"], cwd=work, check=True)
    return path


def archive(stage, destination):
    name = f"skmix-portable-{TARGET}"
    write(stage / "SHA256SUMS.txt", "".join(f"{checksum(f)}  {relative(f, stage)}\n" for f in files(stage)))
    if WINDOWS:
        path = destination / (name + ".zip")
        # Ignore builder-local times and usernames when hashing a field archive.
        with zipfile.ZipFile(path, "w") as z:
            for file in files(stage):
                item = zipfile.ZipInfo(relative(file, stage))
                item.compress_type = zipfile.ZIP_DEFLATED
                item.external_attr = 0o100644 << 16
                with file.open("rb") as source, z.open(item, "w") as member:
                    shutil.copyfileobj(source, member)
    else:
        path = destination / (name + ".tar.gz")
        with (path.open("wb") as raw,
              gzip.GzipFile(filename="", fileobj=raw, mode="wb", compresslevel=5, mtime=0) as compressed,
              tarfile.open(fileobj=compressed, mode="w") as z):
            for file in files(stage):
                item = z.gettarinfo(str(file), relative(file, stage))
                item.uid = item.gid = item.mtime = 0
                item.uname = item.gname = "root"
                item.mode = 0o755 if os.access(file, os.X_OK) else 0o644
                with file.open("rb") as source:
                    z.addfile(item, source)
    return path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--destination", type=Path, required=True)
    parser.add_argument("--features", required=True)
    parser.add_argument("--aja-license", type=Path)
    if WINDOWS:
        parser.add_argument("--crt", type=Path, required=True)
        parser.add_argument("--wix", type=Path)
    args = parser.parse_args()
    require("mem-diag" not in args.features, "The memory profiler cannot be packaged")
    args.binary = args.binary.resolve(strict=True)
    destination = args.destination.resolve()
    destination.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="skmix-package-") as directory:
        work = Path(directory)
        stage = work / "skmix"
        stage.mkdir()
        prepare(stage, args.binary)
        versions = rust_licenses(stage, args.features)
        env = windows(stage, args) if WINDOWS else linux(stage, args)
        versions += media(stage, env)
        notice = (ROOT / "THIRD_PARTY_NOTICES.txt").read_text(encoding="utf-8")
        write(stage / "THIRD_PARTY_NOTICES.txt", notice + "\nACTUAL BUILD\n\n" + "\n".join(versions) + "\n")
        # A failed MSI validation must not put a rejected package in the output directory.
        with tempfile.TemporaryDirectory(prefix="pending-", dir=destination) as pending:
            results = [archive(stage, Path(pending))]
            if WINDOWS and args.wix:
                results.append(wix(stage, work, Path(pending), args.wix.resolve(strict=True)))
            for result in results:
                record = f"{checksum(result)}  {result.name}\n"
                result.replace(destination / result.name)
                write(destination / (result.name + ".sha256"), record)
                print(record.rstrip())


if __name__ == "__main__":
    main()
