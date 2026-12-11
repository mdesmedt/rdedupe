# Working on rdedupe

This repo uses a Nix flake. The Rust toolchain (cargo, rustc, clippy, rustfmt, cargo-deny) and the `sqlite3` CLI live in the dev shell, which direnv activates (`nix develop` otherwise).

Commands:

```sh
cargo build
cargo test
cargo fmt
cargo clippy --all-targets -- -D warnings
cargo deny check   # dependency advisories, licenses and sources (deny.toml)
```

Never git commit without being specifically instructed by the developer to do so.

## The VM test suite

`tests/vm.rs` is the end-to-end suite. It needs root (mkfs, loop mounts) so `cargo test` skips it. It runs in a throwaway NixOS VM:

```sh
./runvm.sh          # or: nix flake check
```

The suite itself takes a couple of seconds, and the whole VM run under 20. Always run it with a timeout (`timeout 60 ./runvm.sh`): if it trips, a test is hanging, and that's a bug to find, not a reason to raise the timeout.
