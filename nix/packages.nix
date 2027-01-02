# ==================================================================================================
# oxide-code Packages
# ==================================================================================================

{
  pkgs,
  rustPlatform,
  version,
  src,
  externalPluginPackages ? { },
  externalResourcePackages ? { },
}:
let
  inherit (pkgs) lib;

  mkPackage =
    {
      pname,
      description,
      buildInputs ? [ ],
      nativeBuildInputs ? [ ],
      postFixup ? "",
    }:
    rustPlatform.buildRustPackage {
      inherit
        pname
        version
        src
        buildInputs
        postFixup
        ;
      cargoLock.lockFile = ../Cargo.lock;
      cargoBuildFlags = [
        "-p"
        pname
      ];
      nativeBuildInputs = lib.optionals (buildInputs != [ ]) [ pkgs.pkg-config ] ++ nativeBuildInputs;
      # Tests run in CI via cargo test.
      doCheck = false;
      meta = {
        inherit description;
        homepage = "https://github.com/hakulab/oxide-code";
        license = lib.licenses.mit;
        mainProgram = pname;
      };
    };

  plugins = import ./plugins.nix lib;

  extraBuildInputs = {
    ox-plugin-auth-openai = [ pkgs.aws-lc ];
    ox-plugin-catalog = [ pkgs.aws-lc ];
    ox-plugin-mcp = [ pkgs.aws-lc ];
    ox-plugin-stats = [ pkgs.sqlite ];
  };

  ox = mkPackage {
    pname = "ox";
    description = "Minimal Rust core AI coding agent harness";
    buildInputs = [
      pkgs.aws-lc
      pkgs.sqlite
    ];
    nativeBuildInputs = lib.optionals pkgs.stdenv.hostPlatform.isLinux [
      pkgs.makeBinaryWrapper
    ];
    postFixup = lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
      wrapProgram $out/bin/ox --suffix PATH : ${lib.makeBinPath [ pkgs.bubblewrap ]}
    '';
  };

  workspacePlugins = lib.filterAttrs (_: plugin: !plugin.external) plugins;

  workspacePluginPackages = lib.mapAttrs (
    pname: plugin:
    mkPackage {
      inherit pname;
      inherit (plugin) description;
      buildInputs = extraBuildInputs.${pname} or [ ];
    }
  ) workspacePlugins;

  pluginPackages = workspacePluginPackages // externalPluginPackages;

  ox-resources =
    let
      esc = lib.escapeShellArg;
      resourcePackages = {
        default = lib.cleanSource ../packages/default;
      }
      // externalResourcePackages;
      packageNames = builtins.attrNames resourcePackages;
      installCommands = lib.concatStringsSep "\n" (
        lib.mapAttrsToList (name: path: ''
          cp -r ${esc path} "$out/share/ox/packages/"${esc name}
          test -f "$out/share/ox/packages/"${esc name}/package.toml
        '') resourcePackages
      );
    in
    pkgs.runCommand "ox-resources-${version}"
      {
        passthru = {
          inherit packageNames;
          packages = lib.genAttrs packageNames (name: "${ox-resources}/share/ox/packages/${name}");
        };
        meta = {
          description = "Bundled official resource packages for oxide-code";
          homepage = "https://github.com/hakulab/oxide-code";
          license = lib.licenses.mit;
        };
      }
      ''
        mkdir -p $out/share/ox/packages
        ${installCommands}
      '';

  mkOx = import ./mk-ox.nix;

  oxWithPlugins = mkOx {
    inherit pkgs ox;
    plugins = builtins.attrValues pluginPackages;
    resourcePackages = ox-resources.packages;
    description = "oxide-code with bundled official plugins and resources";
  };
in
{
  default = oxWithPlugins;
  inherit ox ox-resources;
}
// pluginPackages
