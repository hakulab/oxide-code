# ==================================================================================================
# Official Plugin Discovery
# ==================================================================================================

lib:
let
  pluginDirs = lib.filterAttrs (name: type: type == "directory" && lib.hasPrefix "ox-plugin-" name) (
    builtins.readDir ../plugins
  );

  workspacePlugins = lib.mapAttrs' (
    dir: _:
    let
      cargoToml = builtins.fromTOML (builtins.readFile (lib.path.append ../plugins "${dir}/Cargo.toml"));
      inherit (cargoToml.package) name description;
    in
    lib.nameValuePair name {
      package = name;
      shortName = lib.removePrefix "ox-plugin-" name;
      inherit description;
      external = false;
    }
  ) pluginDirs;

  externalPlugins = {
    ox-plugin-memory = {
      package = "ox-plugin-memory";
      shortName = "memory";
      description = "Multi-harness persistent memory plugin for oxide-code (from agent-memory)";
      external = true;
    };
  };
in
workspacePlugins // externalPlugins
