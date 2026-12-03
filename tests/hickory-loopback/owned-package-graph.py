import hashlib, io, os, pathlib, re, shutil, subprocess, sys, tarfile, threading, tomllib
from http.server import ThreadingHTTPServer

root = pathlib.Path(os.environ['PROOF_ROOT'])
sys.path.insert(0, str(root / 'source/tools'))
import stage

names = ['laputa-hickory-proto', 'laputa-hickory-net', 'laputa-hickory-resolver']
stage.OWNED_NAMES.update(names + ['fnd8-package-probe'])
state = stage.RegistryState()
server = ThreadingHTTPServer(('127.0.0.1', 0), stage.make_handler(state, 'http://placeholder'))
origin = f'http://127.0.0.1:{server.server_address[1]}'
server.RequestHandlerClass = stage.make_handler(state, origin)
thread = threading.Thread(target=server.serve_forever)
thread.start()
index = f'sparse+{origin}/index/'
config = stage.cargo_config(index)
os.environ['CARGO_REGISTRIES_STAGING_INDEX'] = index
os.environ['CARGO_REGISTRIES_STAGING_TOKEN'] = 'local'
output = root / 'artifacts'; output.mkdir(exist_ok=True)
hickory = pathlib.Path(os.environ['HICKORY_SOURCE'])
try:
    for name in names:
        subprocess.run(['cargo', 'publish', '-p', name, '--registry', 'staging', '--token', 'local', '--no-verify', '--allow-dirty', *config], cwd=hickory, check=True, timeout=300)
        data = state.crate(name, '0.26.3')
        if data is None: raise SystemExit(f'no staged archive for {name}')
        (output / f'{name}-0.26.3.crate').write_bytes(data)
        print(name, hashlib.sha256(data).hexdigest(), flush=True)
    probe = root / 'probe'; (probe / 'src').mkdir(parents=True, exist_ok=True)
    (probe / 'Cargo.toml').write_text('''[package]\nname = "fnd8-package-probe"\nversion = "0.1.0"\nedition = "2021"\ndescription = "Local package resolution probe"\nlicense = "MIT"\n[workspace]\n[dependencies]\nhickory-resolver = { package = "laputa-hickory-resolver", version = "=0.26.3", default-features = false }\n''')
    (probe / 'src/lib.rs').write_text('pub use hickory_resolver::Resolver;\n')
    subprocess.run(['cargo', 'publish', '--registry', 'staging', '--token', 'local', '--no-verify', '--allow-dirty', *config], cwd=probe, check=True, timeout=300)
    data = state.crate('fnd8-package-probe', '0.1.0')
    if data is None: raise SystemExit('no probe archive')
    (output / 'fnd8-package-probe-0.1.0.crate').write_bytes(data)
    with tarfile.open(fileobj=io.BytesIO(data), mode='r:gz') as archive:
        manifest = archive.extractfile('fnd8-package-probe-0.1.0/Cargo.toml').read().decode()
    dependency = tomllib.loads(manifest)['dependencies']['hickory-resolver']
    print('normalized dependency:', dependency, flush=True)
    if dependency.get('version') != '=0.26.3' or dependency.get('package') != 'laputa-hickory-resolver' or 'git' in dependency or 'rev' in dependency: raise SystemExit('unexpected normalized dependency')
    consumer = root / 'consumer'; (consumer / 'src').mkdir(parents=True, exist_ok=True)
    (consumer / 'Cargo.toml').write_text('[package]\nname = "fnd8-package-consumer"\nversion = "0.1.0"\nedition = "2021"\n[workspace]\n[dependencies]\nfnd8-package-probe = "=0.1.0"\n')
    (consumer / 'src/lib.rs').write_text('pub use fnd8_package_probe::Resolver;\n')
    shutil.copy2(hickory / 'Cargo.lock', consumer / 'Cargo.lock')
    tree = subprocess.check_output(['cargo', 'tree', '-e', 'normal,build', *config], cwd=consumer, text=True, timeout=300)
    (output / 'consumer.tree').write_text(tree)
    print(tree, flush=True)
    for target in ['x86_64-unknown-linux-musl', 'aarch64-unknown-linux-musl', 'aarch64-apple-darwin']:
        common = ['-p', 'laputa-hickory-resolver', '--no-default-features', '--target', target, '-e', 'normal,build,features', '--prefix', 'depth', '-f', '{p} {f}']
        source = subprocess.check_output(['cargo', 'tree', '--locked', '--offline', *common], cwd=hickory, text=True, timeout=300)
        staged = subprocess.check_output(['cargo', 'tree', '--locked', *[x for x in common if x != '--no-default-features'], *config], cwd=consumer, text=True, timeout=300)
        normalize = lambda value: [re.sub(r' \([^)]*\)', '', line) for line in value.splitlines()]
        (output / f'{target}-source.tree').write_text(source)
        (output / f'{target}-staged.tree').write_text(staged)
        if normalize(source) != normalize(staged):
            raise SystemExit(f'{target}: source and staged dependency graphs differ')
        print(f'{target}: STAGED_GRAPH_MATCH', flush=True)
    print('STAGED_PACKAGE_RESOLUTION_OK', flush=True)
finally:
    server.shutdown(); thread.join(); server.server_close()
