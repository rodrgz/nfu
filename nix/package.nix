{
  lib,
  rustPlatform,
  makeWrapper,
  curl,
  git,
  nix,
}:
rustPlatform.buildRustPackage {
  pname = "nfu";
  version = (lib.importTOML ../Cargo.toml).package.version;

  src = lib.cleanSourceWith {
    src = ../.;
    filter =
      path: type:
      let
        base = baseNameOf (toString path);
        rel = lib.removePrefix (toString ../. + "/") (toString path);
      in
      base == "Cargo.toml"
      || base == "Cargo.lock"
      || rel == "README.md"
      || rel == "src"
      || lib.hasPrefix "src/" rel
      || rel == "lib"
      || rel == "lib/channel-pkgs.nix"
      || rel == "lib/discovery.nix"
      || rel == "tests"
      || lib.hasPrefix "tests/integration" rel
      || rel == "tests/fixtures"
      || lib.hasPrefix "tests/fixtures/" rel;
  };

  cargoLock.lockFile = ../Cargo.lock;

  nativeBuildInputs = [ makeWrapper ];

  # Integration tests invoke git in temporary directories.
  nativeCheckInputs = [ git ];

  postInstall = ''
    wrapProgram "$out/bin/nfu" \
      --prefix PATH : ${
        lib.makeBinPath [
          git
          curl
        ]
      } \
      --suffix PATH : ${lib.makeBinPath [ nix ]}
  '';

  meta = {
    description = "Transactional Nix flake updater with binary-cache checks and per-package fallbacks";
    homepage = "https://github.com/rodrgz/nfu";
    license = lib.licenses.mit;
    mainProgram = "nfu";
    platforms = lib.platforms.unix;
  };
}
