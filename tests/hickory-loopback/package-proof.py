import os
import re
import shutil
import subprocess
import sys
import threading
import tempfile
from pathlib import Path
from http.server import ThreadingHTTPServer

root = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(root / 'tools'))
import stage

def main() -> None:
    os.chdir(root)
    base = root / 'tests/hickory-loopback'
    scratch = root / '.work/tmp'
    scratch.mkdir(parents=True, exist_ok=True)
    out = Path(tempfile.mkdtemp(prefix='hickory-packaged-', dir=scratch))
    tmp = out / 'tmp'
    tmp.mkdir()
    os.environ['TMPDIR'] = str(tmp)
    os.environ.setdefault('CARGO_TARGET_DIR', str(out / 'target'))
    os.environ.setdefault('CARGO_BUILD_JOBS', '1')
    print(f'packaged proof output: {out}', flush=True)
    consumer = out / 'consumer'
    consumer.mkdir()
    shutil.copytree(base / 'src', consumer / 'src')
    manifest = (base / 'Cargo.toml').read_text()
    old = 'smol = { package = "laputa-smol", path = "../../crates/smol" }'
    new = 'smol = { package = "laputa-smol", version = "=0.3.0" }'
    if old not in manifest:
        raise SystemExit('unexpected fixture manifest')
    (consumer / 'Cargo.toml').write_text(manifest.replace(old, new))
    shutil.copy2(base / 'Cargo.lock', consumer / 'Cargo.lock')

    wanted = {'laputa-smol'}
    while True:
        expanded = wanted | {dependency for dependent, dependency in stage.INVENTORY.edges if dependent in wanted}
        if expanded == wanted:
            break
        wanted = expanded
    order = [name for name in stage.INVENTORY.order if name in wanted]
    state = stage.RegistryState()
    server = ThreadingHTTPServer(('127.0.0.1', 0), stage.make_handler(state, 'http://placeholder'))
    origin = f'http://127.0.0.1:{server.server_address[1]}'
    server.RequestHandlerClass = stage.make_handler(state, origin)
    thread = threading.Thread(target=server.serve_forever)
    thread.start()
    index = f'sparse+{origin}/index/'
    os.environ['CARGO_REGISTRIES_STAGING_INDEX'] = index
    os.environ['CARGO_REGISTRIES_STAGING_TOKEN'] = 'local'
    config = stage.cargo_config(index)
    try:
        baseline = subprocess.check_output(['cargo', 'tree', '--locked', '--manifest-path', str(base / 'Cargo.toml'), '-e', 'normal,build,dev', '--prefix', 'depth', '-f', '{p} {f}'], text=True, timeout=180)
        for name in order:
            print(f'packaging {name}', flush=True)
            subprocess.run(['cargo', 'publish', '-p', name, '--registry', 'staging', '--token', 'local', '--no-verify', '--allow-dirty', *config], check=True, timeout=600)
        stage.check_artifacts(state, order)
        packages = out / 'crates'
        packages.mkdir()
        for name in order:
            version = stage.OWNED_VERSIONS[name]
            (packages / f'{name}-{version}.crate').write_bytes(state.crate(name, version))
        subprocess.run(['cargo', 'test', '--manifest-path', str(consumer / 'Cargo.toml'), '-j', '1', *config], check=True, timeout=1800)
        candidate = subprocess.check_output(['cargo', 'tree', '--locked', '--manifest-path', str(consumer / 'Cargo.toml'), '-e', 'normal,build,dev', '--prefix', 'depth', '-f', '{p} {f}', *config], text=True, timeout=180)
        revision = 'rev=bd37cafbdd86112a6da32878f8c9bab22e14377e'
        if revision not in baseline or revision not in candidate:
            raise SystemExit('Hickory revision is missing from the graph')
        def normalize(tree: str) -> list[str]:
            return [re.sub(r' \((?:/[^)]*|https?://[^)]*)\)', '', line) for line in tree.splitlines()]
        (out / 'baseline.tree').write_text(baseline)
        (out / 'packaged.tree').write_text(candidate)
        if normalize(baseline) != normalize(candidate):
            raise SystemExit('packaged dependency graph differs from pinned baseline')
        print('PACKAGED GRAPH MATCHES PINNED BASELINE', flush=True)
    finally:
        server.shutdown()
        thread.join()
        server.server_close()


if __name__ == "__main__":
    main()
