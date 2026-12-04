# pluginkit-build

**pluginkit-build** is the tooling crate for [pluginkit](https://crates.io/crates/pluginkit): what a plugin author or a host application does with a plugin directory before and after loading it. It is a library first. The `pluginkit-build` command line is a thin layer over the same functions, adding argument parsing and printing.

- `check`: a static report on a plugin directory before it is loaded (manifest, permission spelling, the host it targets, entry script compilation, signature, heuristic contract checks).
- `new`: a minimal plugin scaffold (`plugin.kdl` + `main.rhai`).
- `compile_grain`, `pack_dir`, `keygen`: build signed grain bytecode distributions without shipping source.
- `install`, `list_installed`: validate and place a plugin zip, and list what is installed with its signature status. Neither one loads plugins.

## Command line

```sh
cargo install pluginkit-build

pluginkit-build new my-plugin && pluginkit-build check my-plugin
pluginkit-build grain my-plugin                         # source to bytecode, plus the function table
pluginkit-build keygen                                 # signing key pair
pluginkit-build sign my-plugin --key-file <seed file>  # writes plugin.sig
pluginkit-build pack my-plugin --out my-plugin.zip --key-file <seed file>
pluginkit-build install my-plugin.zip --root <plugins dir>
pluginkit-build list <plugins dir> --trusted-key <public key hex>
pluginkit-build run my-plugin --call some_fn '{"n": 3}'
```

`check` prints one line per finding (`✓` pass, `⚠` heuristic warning, `✗` failure) and exits with a non-zero code when there is a failure. From a repository checkout, `cargo run -p pluginkit-build -- <subcommand>` works without installing anything.

## As a library

A host that has its own plugin manager or developer tools can call the same functions and get structured results instead of printed text:

```toml
[dependencies]
pluginkit-build = "0.3"
```

```rust
use pluginkit_build::{check, CheckLevel, CheckOptions};

let report = check("my-plugin".as_ref(), CheckOptions::default());
for item in &report.items {
    println!("{item}");
}
let failed = report
    .items
    .iter()
    .any(|item| item.level == CheckLevel::Fail);
```

| Function | Returns |
| --- | --- |
| `new_plugin(dir, ScaffoldOptions)` | the plugin id and the manifest file name it wrote |
| `check(dir, CheckOptions)` | a `CheckReport`: one `CheckItem` per finding, each `Ok`, `Warn` or `Fail` |
| `compile_grain(dir)` | paths and sizes of the bytecode and function table |
| `pack_dir(src, out, seed)` | the zip path, its entries and the signing public key |
| `keygen()` | the seed and the public key, as hex |
| `install(zip, root, InstallRequest)` | the installed manifest and, on an upgrade, the permissions the new version added |
| `list_installed(root, trusted_keys)` | each plugin's directory, manifest and signature status |
| `run(dir, host_file, call)` | the output lines and the failure, kept apart |

Problems with the plugin are reported in the result, not as an error: `check` always returns a report, and a failing render in `run` sets `error` while keeping the logs. Errors are `String`, with the same text the command line prints. `CheckOptions` selects a host descriptor file (`pluginkit-host.toml`) and extra permissions to treat as known; without one, the descriptor is looked up upwards from the plugin directory.

Signing, packaging and installing at the lower level live in `pluginkit` itself (`pluginkit::sign`, `pluginkit::pack`, `PluginHost::install_zip_with`); this crate adds the defaults, the scaffolding and the reporting on top.

## Building

```sh
cargo test -p pluginkit-build
```

The command-line output is covered by `tests/cli.rs`.
