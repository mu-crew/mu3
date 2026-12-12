{
  description = "mu3: Durable crew-coordination state machine for T3 Code.";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
    }:
    let
      cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
      msrv = cargoToml.package.rust-version;

      mu3-package =
        {
          lib,
          pkg-config,
          rustPlatform,
          sqlite,
        }:
        rustPlatform.buildRustPackage {
          pname = "mu3";
          version = cargoToml.package.version;

          nativeBuildInputs = [ pkg-config ];
          buildInputs = [ sqlite ];

          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              ./src
              ./skills
              ./prompts
              ./tests
              ./docs
              ./Cargo.toml
              ./Cargo.lock
              ./README.md
              ./LICENSE
            ];
          };

          cargoLock = {
            lockFile = ./Cargo.lock;
          };

          strictDeps = true;

          # Full test suite runs in CI via nix develop.
          doCheck = false;

          meta = {
            description = "Durable crew-coordination state machine for T3 Code";
            homepage = "https://github.com/mu-crew/mu3";
            license = lib.licenses.mit;
            mainProgram = "mu3";
            platforms = lib.platforms.unix;
          };
        };

      inherit (nixpkgs) lib;
      systems = lib.systems.flakeExposed;
      forAllSystems = lib.genAttrs systems;
      nixpkgsFor = forAllSystems (system: nixpkgs.legacyPackages.${system});
    in
    {
      checks = forAllSystems (system: {
        inherit (self.packages.${system}) mu3-debug;
      });

      devShells = forAllSystems (
        system:
        let
          pkgs = nixpkgsFor.${system};
          msrvRust = (pkgs.extend rust-overlay.overlays.default).rust-bin.stable."${msrv}.0".minimal;
        in
        {
          default = pkgs.mkShell {
            packages = [
              pkgs.rustc
              pkgs.cargo
              pkgs.clippy
              pkgs.rustfmt
              pkgs.git
              pkgs.ripgrep
              pkgs.fd
            ]
            ++ lib.optional pkgs.stdenv.hostPlatform.isLinux pkgs.procps;
          };
          msrv = pkgs.mkShell {
            packages = [
              msrvRust
              pkgs.git
            ];
          };
        }
      );

      formatter = forAllSystems (system: nixpkgsFor.${system}.nixfmt);

      packages = forAllSystems (
        system:
        let
          mu3 = nixpkgsFor.${system}.callPackage mu3-package { };
        in
        {
          inherit mu3;
          mu3-debug = mu3.overrideAttrs (
            newAttrs: oldAttrs: {
              pname = oldAttrs.pname + "-debug";
              cargoBuildType = "debug";
              cargoCheckType = newAttrs.cargoBuildType;
              dontStrip = true;
            }
          );
          default = mu3;
        }
      );

      overlays.default = final: _: {
        mu3 = final.callPackage mu3-package { };
      };
    };
}
