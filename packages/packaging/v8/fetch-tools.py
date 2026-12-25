"""Downloads the tools that V8 is built with, and stops at one that has not the hash we expect. rusty_v8 has scripts for the
same, which do not look at the hashes. Stops as well if V8 wants other libraries than rusty_v8 has. build.sh puts these where they are looked for, and builds without a network.

    python3 -I fetch-tools.py <folder of rusty_v8> <folder for the tools>
"""
import hashlib
import json
import os
import platform
import subprocess
import sys
import tarfile
import urllib.parse
import urllib.request
import zipfile

rusty_v8, tools = map(os.path.abspath, sys.argv[1:])
system = {"Linux": "linux", "Darwin": "mac"}[platform.system()]
processor = {"x86_64": "x64", "arm64": "arm64"}[platform.machine()]


def download(url: str, sha256: str) -> str:
    # What follows is a signature, which lets whoever has it download.
    address = url.partition("?")[0]
    with urllib.request.urlopen(url) as answer:
        data = answer.read()
    found = hashlib.sha256(data).hexdigest()
    if found != sha256:
        sys.exit(f"{address} has the hash {found}, and {sha256} was expected")
    print(found, address, flush=True)
    path = os.path.join(tools, "download")
    with open(path, "wb") as file:
        file.write(data)
    return path


def ask(question: str, **parameters: str) -> dict:
    url = f"https://chrome-infra-packages.appspot.com/_ah/api/repo/v1/{question}?{urllib.parse.urlencode(parameters)}"
    with urllib.request.urlopen(url) as answer:
        return json.load(answer)


def read_deps() -> dict:
    """DEPS is a Python program. It comes from the sources that take-source.sh has compared."""
    names: dict = {"Str": str, "Var": lambda name: names["vars"].get(name, "")}
    with open(os.path.join(rusty_v8, "v8/DEPS")) as file:
        exec(file.read(), names)
    return names


deps = read_deps()
os.makedirs(tools)

# V8 is built with the libraries of rusty_v8. They have to be those that this V8 names itself. `build` is one of Deno's own.
submodules = subprocess.run(["git", "ls-tree", "-r", "HEAD"], cwd=rusty_v8, check=True, capture_output=True, text=True).stdout
for line in submodules.splitlines():
    mode, _, commit, path = line.split(maxsplit=3)
    if mode != "160000" or path in ("v8", "build"):
        continue
    named = deps["deps"].get(path)
    url = named["url"] if isinstance(named, dict) else named
    if url is None or url.rpartition("@")[2] != commit:
        sys.exit(f"rusty_v8 has {path} at {commit}, and V8's DEPS names {url}. Wait for a rusty_v8 that has the libraries of this V8.")

with open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "tools.json")) as file:
    pinned = json.load(file)
here = f"{system}-{'amd64' if processor == 'x64' else processor}"
for name in ("gn", "ninja"):
    wanted = pinned[name]
    if deps["vars"][f"{name}_version"] != wanted["version"]:
        sys.exit(f"V8 asks for {name} {deps['vars'][f'{name}_version']}, and tools.json has {wanted['version']}")
    package = f"{wanted['package']}/{here}"
    found = ask("instance/resolve", package_name=package, version=wanted["version"])["instance_id"]
    url = ask("instance", package_name=package, instance_id=found)["fetch_url"]
    with zipfile.ZipFile(download(url, wanted[here])) as archive:
        archive.extract(name, tools)
    os.chmod(os.path.join(tools, name), 0o755)

conditions = {"host_os": system, "host_cpu": processor}


def is_for_us(thing: dict) -> bool:
    # What is only for the developers of V8, such as clangd, depends on names of its own. Those are not set here.
    try:
        return bool(eval(thing.get("condition", "True"), {}, dict(conditions)))
    except NameError:
        return False


# The compiler for V8, and what reads its headers for the bindings. rusty_v8 looks for the last two inside of itself, takes
# the first that fits, and looks in `.rusty_v8_version` for where they came from.
for name, to, mark in (
    ("third_party/llvm-build/Release+Asserts", os.path.join(tools, "clang"), False),
    ("third_party/llvm-libclang", os.path.join(rusty_v8, "third_party/llvm-libclang"), True),
    ("third_party/rust-toolchain", os.path.join(rusty_v8, "third_party/rust-toolchain"), True),
):
    needed = [thing for thing in deps["deps"][name]["objects"] if is_for_us(thing)]
    if not needed:
        sys.exit(f"V8's DEPS has no {name} for {here}")
    os.makedirs(to, exist_ok=True)
    for thing in needed[:1] if mark else needed:
        url = f"https://storage.googleapis.com/{deps['deps'][name]['bucket']}/{thing['object_name']}"
        with tarfile.open(download(url, thing["sha256sum"])) as archive:
            archive.extractall(to)
        if mark:
            with open(os.path.join(to, ".rusty_v8_version"), "w") as file:
                file.write(url)
os.remove(os.path.join(tools, "download"))
