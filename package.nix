{ lib, rustPlatform, pkg-config, sqlite }:

rustPlatform.buildRustPackage {
  pname = "ledgerline";
  version = (lib.importTOML ./Cargo.toml).package.version;

  # Only the files the build needs, so target/ never lands in the store.
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [ ./Cargo.toml ./Cargo.lock ./src ];
  };
  cargoLock = {
    lockFile = ./Cargo.lock;
    # Git dependencies; bump a hash when Cargo.lock moves to a new commit of that crate.
    outputHashes = {
      "flowmap-0.1.0" = "sha256-Q1QzvToWi9Q9NpPMoG7jx/KFU0aMYLEL0WsSYzea5J0=";
      "palette-0.1.0" = "sha256-uO1kj/tAoDPqA3o95oNSUGsrIewidubhwvMMPlNp0Ng=";
    };
  };

  # nixpkgs links libsqlite3-sys against the system library instead of the bundled copy.
  nativeBuildInputs = [ pkg-config ];
  buildInputs = [ sqlite ];

  meta = {
    description = "Personal finance TUI: SimpleFIN sync, rule-based categories, budgets and net worth";
    mainProgram = "ledgerline";
    license = lib.licenses.mit;
    platforms = lib.platforms.linux;
  };
}
