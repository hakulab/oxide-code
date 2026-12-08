# ==================================================================================================
# oxide-code Development Flake
# ==================================================================================================

{
  description = "oxide-code development environment";

  nixConfig = {
    extra-substituters = [ "https://hakula.cachix.org" ];
    extra-trusted-public-keys = [ "hakula.cachix.org-1:7zwB3fhMfReHdOjh6DmnaLXgqbPDBcojvN9F+osZw0k=" ];
  };

  # ------------------------------------------------------------------------------------------------
  # Inputs
  # ------------------------------------------------------------------------------------------------
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";

    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    devkit = {
      url = "github:hakulab/devkit/v5";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  # ------------------------------------------------------------------------------------------------
  # Outputs
  # ------------------------------------------------------------------------------------------------
  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
      devkit,
    }:
    let
      cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
      inherit (cargoToml.workspace.package) version;
    in
    (devkit.lib.eachSystem devkit.lib.systems (
      system:
      let
        pkgs = nixpkgs.legacyPackages.${system};

        rustBin = rust-overlay.lib.mkRustBin { } pkgs;
        rustToolchain = rustBin.fromRustupToolchainFile ./rust-toolchain.toml;
        rustPlatform = pkgs.makeRustPlatform {
          cargo = rustToolchain;
          rustc = rustToolchain;
        };

        # ------------------------------------------------------------------------------------------
        # Packages
        # ------------------------------------------------------------------------------------------
        mkPackage =
          {
            pname,
            description,
            buildInputs ? [ ],
          }:
          rustPlatform.buildRustPackage (
            {
              inherit pname version buildInputs;
              src = pkgs.lib.cleanSource ./.;
              cargoLock.lockFile = ./Cargo.lock;
              cargoBuildFlags = [
                "-p"
                pname
              ];
              # Tests run in CI via cargo test.
              doCheck = false;
              meta = {
                inherit description;
                homepage = "https://github.com/hakulab/oxide-code";
                license = pkgs.lib.licenses.mit;
                mainProgram = pname;
              };
            }
            // pkgs.lib.optionalAttrs (buildInputs != [ ]) {
              nativeBuildInputs = [ pkgs.pkg-config ];
            }
          );

        ox = mkPackage {
          pname = "ox";
          description = "Minimal Rust core AI coding agent harness";
          buildInputs = [
            pkgs.aws-lc
            pkgs.sqlite
          ];
        };

        ox-plugin-compaction = mkPackage {
          pname = "ox-plugin-compaction";
          description = "Conversation compaction plugin for oxide-code";
        };

        ox-plugin-mcp = mkPackage {
          pname = "ox-plugin-mcp";
          description = "MCP bridge plugin for oxide-code";
          buildInputs = [ pkgs.aws-lc ];
        };

        ox-plugin-stats = mkPackage {
          pname = "ox-plugin-stats";
          description = "Usage statistics (/stats) plugin for oxide-code";
          buildInputs = [ pkgs.sqlite ];
        };

        # ------------------------------------------------------------------------------------------
        # Pre-commit Hooks
        # ------------------------------------------------------------------------------------------
        dk = devkit.lib.mkLib pkgs;
        preCommit = dk.preCommit {
          src = ./.;
          hooks = {
            # General
            cspell.excludes = [ "\\.snap$" ];
            end-of-file-fixer.excludes = [ "\\.snap$" ];
            trim-trailing-whitespace.excludes = [ "\\.snap$" ];

            # Rust
            clippy = {
              enable = true;
              packageOverrides = {
                cargo = rustToolchain;
                clippy = rustToolchain;
              };
              settings.extraArgs = "--locked --all-targets";
            };
            rustfmt = {
              enable = true;
              packageOverrides = {
                cargo = rustToolchain;
                rustfmt = rustToolchain;
              };
            };

            # Config
            markdownlint-cli2.settings.configPath = ".markdownlint-cli2.jsonc";
            prettier.enable = true;
            taplo.enable = true;

            # Shell
            nu-check.enable = true;
            shellcheck.enable = true;
            shfmt.enable = true;
          };
        };

      in
      {
        # ------------------------------------------------------------------------------------------
        # Packages
        # ------------------------------------------------------------------------------------------
        packages = {
          default = ox;
          inherit
            ox
            ox-plugin-compaction
            ox-plugin-mcp
            ox-plugin-stats
            ;
        };

        # ------------------------------------------------------------------------------------------
        # Dev Shells
        # ------------------------------------------------------------------------------------------
        devShells = {
          default = pkgs.mkShell {
            name = "oxide-code-dev";

            packages = [
              rustToolchain
              dk.nushell
            ]
            ++ builtins.attrValues dk.nodeToolchain
            ++ (with pkgs; [
              cargo-deny
              cargo-insta
              cargo-llvm-cov
            ]);

            inputsFrom = [ preCommit ];

            env.RUST_BACKTRACE = "1";
          };

          website = pkgs.mkShell {
            name = "oxide-code-website";

            packages =
              builtins.attrValues dk.nodeToolchain
              ++ (with pkgs; [
                lychee
                playwright-driver.browsers
              ]);

            env.PLAYWRIGHT_BROWSERS_PATH = "${pkgs.playwright-driver.browsers}";
          };

          website-deploy = pkgs.mkShell {
            name = "oxide-code-website-deploy";
            packages = builtins.attrValues dk.nodeToolchain;
          };
        };

        # ------------------------------------------------------------------------------------------
        # Formatter
        # ------------------------------------------------------------------------------------------
        formatter = pkgs.nixfmt-tree;
      }
    ))
    // {
      # --------------------------------------------------------------------------------------------
      # Overlays
      # --------------------------------------------------------------------------------------------
      overlays.default = _final: prev: {
        inherit (self.packages.${prev.stdenv.hostPlatform.system})
          ox
          ox-plugin-compaction
          ox-plugin-mcp
          ox-plugin-stats
          ;
      };

      # --------------------------------------------------------------------------------------------
      # Home Manager Modules
      # --------------------------------------------------------------------------------------------
      homeManagerModules = {
        default = self.homeManagerModules.oxide-code;
        oxide-code = import ./nix/hm-module.nix self;
      };
    };
}
