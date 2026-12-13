"""Run an independent consumer against the actual .crate archives without publishing."""
import json
import os
import shutil
import subprocess
import tarfile
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
EXAMPLE = ROOT / "examples/kumo-query"


def cargo(*args, cwd=ROOT):
    return subprocess.check_output(["cargo", *args], cwd=cwd)


def main():
    metadata = json.loads(cargo("metadata", "--format-version", "1", "--no-deps", "--locked"))
    excluded = {"kumosql-api", "kumosql-protocol", "kumosql-cli",
                "kumosql-googlesql-fixtures", "kumosql-regression-bench"}
    packages = {p["name"]: p["version"] for p in metadata["packages"] if p["name"] not in excluded and Path(p["manifest_path"]).parent.parent == ROOT / "crates"}
    with tempfile.TemporaryDirectory(prefix="kumosql-app-") as folder:
        app = Path(folder)
        target = Path(os.environ.get("CARGO_TARGET_DIR", metadata["target_directory"])).resolve()
        cargo("package", "--allow-dirty", "--no-verify", "--offline",
              *(arg for name in packages for arg in ("-p", name)))
        shutil.copytree(EXAMPLE / "src", app / "src")
        manifest = (EXAMPLE / "Cargo.toml").read_text(encoding="utf8")
        manifest = manifest.replace('{ path = "../../crates/kumosql" }', f'"={packages["kumosql"]}"')
        manifest += "\n[patch.crates-io]\n"
        for name, version in packages.items():
            archive = f"{name}-{version}"
            with tarfile.open(target / "package" / f"{archive}.crate") as package:
                package.extractall(app, filter="data")
            manifest += f'{name} = {{ path = "{archive}" }}\n'
        (app / "Cargo.toml").write_text(manifest, encoding="utf8")
        shutil.copyfile(ROOT / "Cargo.lock", app / "Cargo.lock")
        resolved = json.loads(cargo("metadata", "--offline", "--format-version", "1", cwd=app))
        for package in resolved["packages"]:
            if package["name"].startswith("kumosql"):
                assert Path(package["manifest_path"]).is_relative_to(app)
            assert package["name"] not in {"reqwest", "arrow-array"}
        result = cargo("run", "--frozen", "--target-dir", str(target), cwd=app)
        print(result.decode("utf8"))


if __name__ == "__main__":
    main()
