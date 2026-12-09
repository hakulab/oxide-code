# ==================================================================================================
# Official Plugin Discovery
# ==================================================================================================

lib:
let
  pluginDirs = lib.filterAttrs (name: type: type == "directory" && lib.hasPrefix "ox-plugin-" name) (
    builtins.readDir ../plugins
  );
in
lib.mapAttrs' (
  dir: _:
  let
    cargoToml = builtins.fromTOML (builtins.readFile ../plugins/${dir}/Cargo.toml);
    inherit (cargoToml.package) name description;
  in
  lib.nameValuePair name {
    package = name;
    shortName = lib.removePrefix "ox-plugin-" name;
    inherit description;
  }
) pluginDirs
