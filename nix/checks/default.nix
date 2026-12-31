# ==================================================================================================
# oxide-code Flake Checks
# ==================================================================================================

{
  pkgs,
  self,
  system,
}:
let
  inherit (pkgs) lib;
  mkOx = import ../mk-ox.nix;
  selfPkgs = self.packages.${system};

  hmBaseModule =
    { lib, ... }:
    {
      options.home.packages = lib.mkOption {
        type = lib.types.listOf lib.types.package;
        default = [ ];
      };
      options.xdg.configFile = lib.mkOption {
        type = lib.types.attrsOf lib.types.anything;
        default = { };
      };
      config._module.args = {
        inherit pkgs;
      };
    };

  evalHm =
    oxCfg:
    lib.evalModules {
      modules = [
        self.homeManagerModules.default
        hmBaseModule
        { config.programs.oxide-code = oxCfg; }
      ];
    };

  hmDefault = evalHm { enable = true; };
  hmBare = evalHm {
    enable = true;
    defaultPlugins = lib.mapAttrs (_: _: false) hmDefault.config.programs.oxide-code.defaultPlugins;
    defaultResources.enable = false;
  };

  fastPathOk =
    mkOx {
      inherit pkgs;
      inherit (selfPkgs) ox;
    } == selfPkgs.ox;

  hmDefaultOk =
    hmDefault.config.home.packages == [ hmDefault.config.programs.oxide-code.finalPackage ]
    &&
      hmDefault.config.programs.oxide-code.finalPackage != hmDefault.config.programs.oxide-code.package;
  hmBareOk =
    hmBare.config.programs.oxide-code.finalPackage == hmBare.config.programs.oxide-code.package;

  customResource = pkgs.writeTextDir "package.toml" ''
    name = "custom-smoke"
    version = "0.1.0"
    description = "Smoke test resource package"
  '';

  customOx = mkOx {
    inherit pkgs;
    inherit (selfPkgs) ox;
    plugins = [ selfPkgs.ox-plugin-tools ];
    resourcePackages = {
      custom-smoke = customResource;
    };
    extraWrapperArgs = [
      "--run"
      ''[ -z "''${OX_WRAPPER_MARKER:-}" ] || printf ok > "$OX_WRAPPER_MARKER"''
    ];
    name = "ox-wrapped-layout-test";
  };

  benchFootprintSrc = lib.fileset.toSource {
    root = ../../scripts;
    fileset = lib.fileset.unions [
      ../../scripts/bench-footprint.nu
      ../../scripts/bench-footprint.test.nu
      ../../scripts/lib/nix-tools.nu
    ];
  };
in
{
  package = selfPkgs.default;

  bench-footprint-tests =
    pkgs.runCommand "ox-bench-footprint-tests-check"
      {
        nativeBuildInputs = [ pkgs.nushell ];
      }
      ''
        nu ${benchFootprintSrc}/bench-footprint.test.nu
        touch "$out"
      '';

  bundled-resources =
    pkgs.runCommand "ox-bundled-resources-check"
      {
        OX_BIN = "${selfPkgs.default}/bin/ox";
        SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
        nativeBuildInputs = [ pkgs.nushell ];
      }
      ''
        nu ${./bundled-resources.nu}
        touch "$out"
      '';

  wrapped-layout =
    assert fastPathOk;
    assert hmDefaultOk;
    assert hmBareOk;
    pkgs.runCommand "ox-wrapped-layout-check"
      {
        OX_DEFAULT = selfPkgs.default;
        OX_CUSTOM = customOx;
        SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
        nativeBuildInputs = [ pkgs.nushell ];
      }
      ''
        nu ${./wrapped-layout.nu}
        touch "$out"
      '';
}
// lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
  linux-bwrap-wrapper =
    pkgs.runCommand "ox-linux-bwrap-wrapper-check"
      {
        BWRAP_BIN = lib.makeBinPath [ pkgs.bubblewrap ];
        OX_CORE = selfPkgs.ox;
        OX_DEFAULT = selfPkgs.default;
        nativeBuildInputs = [ pkgs.nushell ];
      }
      ''
        nu ${./linux-bwrap.nu}
        touch "$out"
      '';
}
