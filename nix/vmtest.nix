# The end to end suite, run in a throwaway VM because everything it does needs
# root: the mkfs and loop mount behind every test's own filesystem.
#
# `rdedupe` is the flake's package; the suite is built from its source and tests
# that same code.
{ pkgs, rdedupe }:

let
  # The suite built as a binary, so the VM can run it without a toolchain or a
  # source tree. `cargo test` leaves this target alone, so it has to be asked
  # for by name.
  vmtest = rdedupe.overrideAttrs (old: {
    pname = "rdedupe-vmtest";
    nativeBuildInputs = old.nativeBuildInputs ++ [ pkgs.jq ];
    buildPhase = ''
      runHook preBuild
      cargo test --release --test vm --no-run --message-format=json \
        > cargo-test.json
      runHook postBuild
    '';
    # Nothing to check: running the suite is what the VM is for.
    doCheck = false;
    installPhase = ''
      runHook preInstall
      install -Dm755 \
        "$(jq -r 'select(.profile.test == true) | .executable' cargo-test.json | head -1)" \
        $out/bin/rdedupe-vmtest
      runHook postInstall
    '';
  });
in
pkgs.testers.runNixOSTest {
  name = "rdedupe";

  nodes.machine = {
    environment.systemPackages = [
      vmtest
      pkgs.btrfs-progs
      pkgs.xfsprogs
      pkgs.e2fsprogs
    ];
    boot.supportedFilesystems = [
      "btrfs"
      "xfs"
      "ext4"
    ];
    # Each test's filesystems live in a tmpfs, so they are spent from this.
    virtualisation.memorySize = 4096;

    # No need for networking
    virtualisation.vlans = [ ];
  };

  testScript = ''
    machine.wait_for_unit("multi-user.target")
    # One at a time: each test holds its filesystems in tmpfs while it runs.
    print(machine.succeed("rdedupe-vmtest --test-threads=1 --nocapture 2>&1"))
  '';
}
