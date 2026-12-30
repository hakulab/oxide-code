# ==================================================================================================
# oxide-code Nix Entry Points
# ==================================================================================================

{
  mkOx = import ./mk-ox.nix;
  mkPackages = import ./packages.nix;
  mkChecks = import ./checks;
  homeManagerModule = import ./hm-module.nix;
}
