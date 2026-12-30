# ==================================================================================================
# oxide-code Nix Entry Points
# ==================================================================================================

{
  mkOx = import ./mk-ox.nix;
  mkPackages = import ./packages.nix;
  homeManagerModule = import ./hm-module.nix;
}
