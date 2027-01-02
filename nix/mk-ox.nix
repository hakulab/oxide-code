# ==================================================================================================
# oxide-code Wrapper Assembly
# ==================================================================================================

{
  pkgs,
  ox,
  plugins ? [ ],
  resourcePackages ? { },
  extraWrapperArgs ? [ ],
  name ? "ox-${ox.version or "wrapped"}",
  description ? ox.meta.description or "oxide-code",
}:
let
  inherit (pkgs) lib;
  esc = lib.escapeShellArg;

  needsWrapper = plugins != [ ] || resourcePackages != { } || extraWrapperArgs != [ ];
  wrapperPkg = if extraWrapperArgs == [ ] then pkgs.makeBinaryWrapper else pkgs.makeWrapper;

  linkResourceCommands = lib.concatStringsSep "\n" (
    lib.mapAttrsToList (pkgName: path: ''
      ln -s ${esc path} "$out/share/ox/packages/"${esc pkgName}
      if [ ! -f "$out/share/ox/packages/"${esc pkgName}/package.toml ]; then
        printf 'mkOx: resource package %s is missing package.toml\n' ${esc pkgName} >&2
        exit 1
      fi
    '') resourcePackages
  );

  wrapperArgs = lib.concatStringsSep " \\\n  " (
    lib.optionals (plugins != [ ]) [
      "--prefix PATH : ${esc (lib.makeBinPath plugins)}"
    ]
    ++ lib.optionals (resourcePackages != { }) [
      "--set-default XDG_DATA_DIRS /usr/local/share:/usr/share"
      ''--prefix XDG_DATA_DIRS : "$out/share"''
    ]
    ++ lib.optionals (extraWrapperArgs != [ ]) [
      (lib.escapeShellArgs extraWrapperArgs)
    ]
  );
in
if !needsWrapper then
  ox
else
  pkgs.runCommand name
    {
      nativeBuildInputs = [ wrapperPkg ];
      meta = (ox.meta or { }) // {
        inherit description;
        mainProgram = "ox";
      };
      passthru = ox.passthru or { };
    }
    ''
      mkdir -p "$out/bin"
      ${lib.optionalString (resourcePackages != { }) ''
        mkdir -p "$out/share/ox/packages"
        ${linkResourceCommands}
      ''}
      makeWrapper ${esc (lib.getExe' ox "ox")} "$out/bin/ox" \
        ${wrapperArgs}
    ''
