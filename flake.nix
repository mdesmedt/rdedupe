{
  description = "rdedupe - file-level deduplication through FIDEDUPERANGE, backed by a persistent hash database";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAll = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forAll (pkgs: rec {
        rdedupe = pkgs.rustPlatform.buildRustPackage {
          pname = "rdedupe";
          version = (pkgs.lib.importTOML ./Cargo.toml).package.version;

          # Only what cargo needs, so edits to docs or Nix files don't rebuild
          # the package or rerun the VM suite.
          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./src
              ./tests
            ];
          };
          cargoLock.lockFile = ./Cargo.lock;

          # nixpkgs' cargo hook sets LIBSQLITE3_SYS_USE_PKG_CONFIG, which links
          # Nix's SQLite in place of the copy rusqlite would otherwise bundle.
          nativeBuildInputs = [ pkgs.pkg-config ];
          buildInputs = [ pkgs.sqlite ];

          meta = {
            description = "File-level deduplication through FIDEDUPERANGE, backed by a persistent hash database";
            homepage = "https://github.com/mdesmedt/rdedupe";
            license = pkgs.lib.licenses.mit;
            mainProgram = "rdedupe";
            platforms = pkgs.lib.platforms.linux;
          };
        };
        default = rdedupe;
      });

      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            cargo
            rustc
            rust-analyzer
            clippy
            rustfmt
            cargo-deny
            sqlite
          ];
        };
      });

      checks = forAll (pkgs: {
        # The end to end suite, in a VM of its own. `nix flake check` runs it.
        vm = import ./nix/vmtest.nix {
          inherit pkgs;
          inherit (self.packages.${pkgs.stdenv.hostPlatform.system}) rdedupe;
        };
      });
    };
}
