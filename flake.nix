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
      url = "github:hakulab/devkit/v7";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    agent-memory = {
      url = "github:hakulab/agent-memory";
      inputs = {
        nixpkgs.follows = "nixpkgs";
        devkit.follows = "devkit";
        rust-overlay.follows = "rust-overlay";
      };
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
      agent-memory,
    }:
    let
      cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
      inherit (cargoToml.workspace.package) version;
      nixLib = import ./nix;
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
        packages = nixLib.mkPackages {
          inherit
            pkgs
            rustPlatform
            version
            ;
          src = pkgs.lib.cleanSource ./.;
          externalPluginPackages = {
            ox-plugin-memory = agent-memory.packages.${system}.ox-plugin-memory;
          };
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

            packages = builtins.attrValues dk.nodeToolchain ++ [ pkgs.lychee ];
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
      overlays.default =
        _final: prev: builtins.removeAttrs self.packages.${prev.stdenv.hostPlatform.system} [ "default" ];

      # --------------------------------------------------------------------------------------------
      # Home Manager Modules
      # --------------------------------------------------------------------------------------------
      homeManagerModules = {
        default = self.homeManagerModules.oxide-code;
        oxide-code = nixLib.homeManagerModule self;
      };
    };
}
