# ==================================================================================================
# oxide-code Development Flake
# ==================================================================================================

{
  description = "oxide-code development environment";

  nixConfig = {
    extra-substituters = [ "https://cache.hakula.xyz" ];
    extra-trusted-public-keys = [ "cache.hakula.xyz-1:QIKkBVb7KTMrX5owSjNM4cPF5qn7BmOqopdKbSfMHe0=" ];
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
      url = "github:hakulab/devkit/v12";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    agent-memory.url = "github:hakulab/agent-memory/v0.1.0";

    plugins = {
      url = "github:hakulab/plugins";
      flake = false;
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
      plugins,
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

        dk = devkit.lib.mkLib pkgs;

        # ------------------------------------------------------------------------------------------
        # Pre-commit Hooks
        # ------------------------------------------------------------------------------------------
        preCommit = dk.preCommit {
          src = ./.;
          hooks = {
            # General
            cspell.excludes = [ "\\.snap$" ];
            end-of-file-fixer.excludes = [ "\\.snap$" ];
            trim-trailing-whitespace.excludes = [ "\\.snap$" ];

            # Rust
            ast-grep = {
              enable = true;
              package = pkgs.ast-grep;
              entry = "${pkgs.lib.getExe pkgs.ast-grep} scan";
              files = "(\\.rs$|^(sgconfig\\.yml|\\.ast-grep/))";
              pass_filenames = false;
            };

            ast-grep-tests = {
              enable = true;
              package = pkgs.ast-grep;
              entry = "${pkgs.lib.getExe pkgs.ast-grep} test";
              args = [ "--skip-snapshot-tests" ];
              files = "^(sgconfig\\.yml|\\.ast-grep/)";
              pass_filenames = false;
            };

            clippy = {
              enable = true;
              packageOverrides = {
                cargo = rustToolchain;
                clippy = rustToolchain;
              };
              settings.extraArgs = "--locked --all-targets";
            };

            rust-conventions.enable = true;

            rustfmt = {
              enable = true;
              packageOverrides = {
                cargo = rustToolchain;
                rustfmt = rustToolchain;
              };
            };

            # Config
            prettier.enable = true;
            taplo.enable = true;

            # Shell
            nu-check.enable = true;
            shellcheck.enable = true;
            shfmt.enable = true;

            # Python
            ruff.enable = true;
            ruff-format.enable = true;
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
          externalResourcePackages = {
            essentials = "${plugins}/plugins/essentials";
          };
        };

        # ------------------------------------------------------------------------------------------
        # Checks
        # ------------------------------------------------------------------------------------------
        checks = {
          package = self.packages.${system}.default;
          bundled-resources =
            pkgs.runCommand "ox-bundled-resources-check"
              {
                OX_BIN = "${self.packages.${system}.default}/bin/ox";
                SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
                nativeBuildInputs = [ pkgs.jq ];
              }
              ''
                bash ${./nix/check-bundled-resources.sh}
                touch "$out"
              '';
          wrapped-layout =
            assert
              nixLib.mkOx {
                inherit pkgs;
                ox = self.packages.${system}.ox;
              } == self.packages.${system}.ox;
            let
              customResource = pkgs.writeTextDir "package.toml" ''
                name = "custom-smoke"
                version = "0.1.0"
                description = "Smoke test resource package"
              '';

              customOx = nixLib.mkOx {
                inherit pkgs;
                ox = self.packages.${system}.ox;
                plugins = [ self.packages.${system}.ox-plugin-tools ];
                resourcePackages = {
                  custom-smoke = customResource;
                };
                extraWrapperArgs = [
                  "--run"
                  "export OX_WRAPPER_SMOKE=1"
                ];
                name = "ox-wrapped-layout-test";
              };
            in
            pkgs.runCommand "ox-wrapped-layout-check"
              {
                OX_DEFAULT = self.packages.${system}.default;
                OX_CUSTOM = customOx;
                SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
                nativeBuildInputs = [ pkgs.jq ];
              }
              ''
                bash ${./nix/check-wrapped-layout.sh}
                touch "$out"
              '';
        }
        // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          linux-bwrap-wrapper = pkgs.runCommand "ox-linux-bwrap-wrapper-check" {
            BWRAP_BIN = pkgs.lib.makeBinPath [ pkgs.bubblewrap ];
            OX_CORE = self.packages.${system}.ox;
            OX_DEFAULT = self.packages.${system}.default;
          } (builtins.readFile ./nix/check-linux-bwrap.sh);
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

            shellHook = ''
              export XDG_DATA_DIRS="${
                self.packages.${system}.ox-resources
              }/share:''${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"
            '';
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
      # Library
      # --------------------------------------------------------------------------------------------
      lib.mkOx = nixLib.mkOx;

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
