"""Verify Windows installation, update, and removal on a disposable CI runner."""
import base64
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import urllib.request

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from release_gate import select_previous_release

APP_ID = "7875f539-aa80-5cd7-83ce-537e5c3f3b8e"
KEYS = (
    rf"Software\{APP_ID}",
    rf"Software\Microsoft\Windows\CurrentVersion\Uninstall\{APP_ID}",
)
ROOT = Path(__file__).resolve().parents[2]
REPOSITORY = os.environ.get("GITHUB_REPOSITORY", "Savage1001/refract")
NOTICES = {
    "LICENSE": "LICENSE",
    "Inter-OFL.txt": "resources/fonts/Inter-OFL.txt",
    "KaTeX-OFL.txt": "native/licenses/KaTeX-OFL.txt",
    "Tree-sitter-MIT.txt": "native/licenses/Tree-sitter-MIT.txt",
}


def assert_registry(present, hive="HKCU", view=64):
    for key in KEYS:
        result = subprocess.run(
            ["reg.exe", "query", rf"{hive}\{key}", f"/reg:{view}"],
            capture_output=True,
        )
        assert result.returncode == (0 if present else 1), (key, result)


def execute(binary, arguments, environment, expected=0, *, silent=True):
    # NSIS requires the directory argument last, with any spaces left unquoted.
    command = subprocess.list2cmdline([str(binary), "/S"] if silent else [str(binary)])
    result = subprocess.run(
        f"{command} {arguments}", env=environment, timeout=600 if silent else 90,
        creationflags=subprocess.CREATE_NO_WINDOW,
    )
    assert result.returncode == expected, (binary, arguments, result.returncode, expected)


def digest(path, algorithm):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, algorithm)


def fetch_previous_installer(current_version):
    """Derive the previous published installer from the latest stable release.

    Returns (version, asset name, download URL, expected SHA-256) taken
    from that release's metadata; fails loudly when there is no stable
    release below the current version carrying the installer asset.
    """
    headers = {"Accept": "application/vnd.github+json"}
    token = os.environ.get("GITHUB_TOKEN") or os.environ.get("GH_TOKEN")
    if token:
        headers["Authorization"] = f"Bearer {token}"
    releases = []
    page = 1
    while True:
        url = f"https://api.github.com/repos/{REPOSITORY}/releases?per_page=100&page={page}"
        request = urllib.request.Request(url, headers=headers)
        with urllib.request.urlopen(request, timeout=120) as response:
            batch = json.load(response)
        assert isinstance(batch, list), type(batch)
        releases.extend(batch)
        if len(batch) < 100:
            break
        page += 1
    previous = select_previous_release(
        releases, current_version, ("Refract-Setup-{version}.exe",)
    )
    name, expected = next(iter(previous["assets"].items()))
    url = (
        f"https://github.com/{REPOSITORY}/releases/download/"
        f"{previous['tag']}/{name}"
    )
    print(f"Previous published installer: {previous['tag']} ({name})", flush=True)
    return previous["version"], name, url, expected


def verify_assets(installer, version):
    assert installer.stat().st_size > 0
    sha256 = digest(installer, "sha256").hexdigest()
    sha512 = base64.b64encode(digest(installer, "sha512").digest()).decode("ascii")
    marker = installer.with_name(f"Refract-Native-Setup-{version}.{sha256}.sha256")
    assert marker.read_bytes() == f"{sha256}  {installer.name}\n".encode("ascii")
    channel = installer.with_name("beta.yml" if "-" in version else "latest.yml")
    assert channel.read_text(encoding="utf-8").splitlines() == [
        f"version: {version}",
        "files:",
        f"  - url: {installer.name}",
        f"    sha512: {sha512}",
        f"    size: {installer.stat().st_size}",
        f"path: {installer.name}",
        f"sha512: {sha512}",
    ]


def verify_relaunch(executable, environment):
    # This runs only on a disposable hosted desktop. Stop the launched binary
    # so the rest of the lifecycle can verify uninstall independently.
    script = r"""
$deadline = [Diagnostics.Stopwatch]::StartNew()
do {
    $app = Get-Process -Name Refract -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -eq $env:REFRACT_CI_RELAUNCHED }
    if ($app) {
        foreach ($instance in $app) {
            if (!$instance.CloseMainWindow() -or !$instance.WaitForExit(10000)) {
                Stop-Process -Id $instance.Id -ErrorAction Stop
                $instance.WaitForExit()
            }
        }
        exit 0
    }
    Start-Sleep -Milliseconds 200
} while ($deadline.Elapsed.TotalSeconds -lt 20)
throw 'The updater did not relaunch Refract.'
"""
    subprocess.run(
        ["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", script],
        env=dict(environment, REFRACT_CI_RELAUNCHED=str(executable)),
        check=True, timeout=45, creationflags=subprocess.CREATE_NO_WINDOW,
    )


def verify_installer(directory, installer, version):
    folder = directory / "Installed Refract"
    local = directory / "local"
    local.mkdir()
    profile = Path(os.environ["APPDATA"]) / "Refract"
    environment = dict(os.environ, LOCALAPPDATA=str(local), REFRACT_DATA_DIR=str(profile))
    project = profile / "projects" / "installer-fixture.tex"
    assert not profile.exists()
    project.parent.mkdir(parents=True)
    project.write_text("Fixture project")
    executable = folder / "Refract.exe"
    installed_version = folder / "refract-native-installed"
    uninstaller = folder / "Uninstall Refract.exe"
    uninstaller_copy = directory / "uninstaller-copy.exe"
    uninstall_args = f"_?={folder}"

    print("Installing Refract and setting up the managed TeX toolchain", flush=True)
    execute(installer, f"/D={folder}", environment)
    assert_registry(True)
    assert executable.is_file() and uninstaller.is_file()
    for name, source in NOTICES.items():
        assert (folder / name).read_bytes() == (ROOT / source).read_bytes(), name
    assert installed_version.read_text().strip() == version
    tools = local / "Refract" / "dependencies" / "TinyTeX" / "bin" / "windows"
    for tool in ("pdflatex", "xelatex", "lualatex", "kpsewhich", "synctex", "bibtex", "biber"):
        assert (tools / f"{tool}.exe").stat().st_size > 1000, tool
    tex_marker = tools / "keep-existing-tex.txt"
    tex_marker.write_text("Existing toolchain")

    print("Checking install and uninstall guards", flush=True)
    shutil.copyfile(uninstaller, uninstaller_copy)
    guard = subprocess.Popen([str(executable)], env=environment)
    try:
        execute(installer, "", environment, 2)
        execute(uninstaller_copy, uninstall_args, environment, 2)
        assert guard.poll() is None
    finally:
        guard.kill()
        guard.wait(timeout=10)

    print("Checking that TeX setup failure preserves the existing installation", flush=True)
    failed = directory / "failed"
    dependencies = failed / "Refract" / "dependencies"
    (dependencies / "setup.lock").mkdir(parents=True)
    execute(installer, "--updated", dict(environment, LOCALAPPDATA=str(failed)), 3)
    assert (dependencies / "setup-error.log").read_text().strip()
    assert_registry(True)
    assert executable.is_file()

    def verify_removal():
        assert_registry(False)
        for name in ["Refract.exe", uninstaller.name, installed_version.name, *NOTICES]:
            assert not (folder / name).exists(), name
        assert project.read_text() == "Fixture project"
        assert tex_marker.read_text() == "Existing toolchain"

    print("Checking native update, TeX reuse, and removal", flush=True)
    unrelated = folder / "preserve.txt"
    unrelated.write_text("User file")
    # Simulate the user removing the Start menu shortcut before updating.
    shortcut = profile.parent / "Microsoft/Windows/Start Menu/Programs/Refract.lnk"
    assert shortcut.is_file()
    shortcut.unlink()
    execute(installer, "--updated --force-run", environment, silent=False)
    verify_relaunch(executable, environment)
    assert not shortcut.exists()
    assert installed_version.read_text().strip() == version
    assert tex_marker.read_text() == "Existing toolchain"
    shutil.copyfile(uninstaller, uninstaller_copy)
    execute(uninstaller_copy, f"--delete-app-data {uninstall_args}", environment, 2)
    execute(uninstaller_copy, uninstall_args, environment)
    verify_removal()
    assert unrelated.read_text() == "User file"
    unrelated.unlink()

    print("Checking upgrade from the previous published package", flush=True)
    previous_version, previous_name, previous_url, previous_sha256 = (
        fetch_previous_installer(version)
    )
    previous_installer = directory / previous_name
    with urllib.request.urlopen(previous_url, timeout=120) as response, previous_installer.open("wb") as file:
        shutil.copyfileobj(response, file)
    assert digest(previous_installer, "sha256").hexdigest() == previous_sha256
    track = profile / "update-settings.json"
    track.write_text('{"track":"beta"}\n')
    execute(previous_installer, f"/D={folder}", environment)
    assert_registry(True)
    # Native installers write the version marker; legacy installers carry
    # their payload under resources/app instead.  Verify whichever layout
    # the published previous release actually installed (the cleanup
    # assertion after the upgrade below covers the legacy payload).
    previous_payload = folder / "resources" / "app"
    if installed_version.is_file():
        assert installed_version.read_text().strip() == previous_version
    else:
        assert previous_payload.is_dir()
    execute(installer, "--updated", environment)
    assert_registry(True)
    assert installed_version.read_text().strip() == version
    assert not previous_payload.exists()
    assert project.read_text() == "Fixture project"
    assert track.read_text() == '{"track":"beta"}\n'
    shutil.copyfile(uninstaller, uninstaller_copy)
    execute(uninstaller_copy, uninstall_args, environment)
    verify_removal()
    assert track.read_text() == '{"track":"beta"}\n'


if __name__ == "__main__":
    if (os.name != "nt" or os.environ.get("GITHUB_ACTIONS") != "true"
            or os.environ.get("RUNNER_ENVIRONMENT") != "github-hosted"):
        sys.exit("The installer lifecycle requires a disposable GitHub-hosted Windows runner.")
    directory, = sys.argv[1:]
    version = (ROOT / "VERSION").read_text().strip()
    installer = (Path(directory) / f"Refract-Setup-{version}.exe").resolve(strict=True)
    verify_assets(installer, version)
    for hive in ("HKCU", "HKLM"):
        for view in (32, 64):
            assert_registry(False, hive, view)
    with tempfile.TemporaryDirectory(prefix="refract-native-installer-") as scratch:
        verify_installer(Path(scratch), installer, version)
