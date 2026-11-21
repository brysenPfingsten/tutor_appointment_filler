{
  description = "Terminal UI for filling in EAB Navigate appointment summaries";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
    }:
    {
      # Home Manager module. In your Home Manager config:
      #
      #   imports = [ inputs.tas.homeManagerModules.default ];
      #
      #   programs.tas = {
      #     enable = true;
      #     userId = "1234567";
      #   };
      #
      # Don't put EAB_SESSION here: everything in this module ends up in the world-readable
      # /nix/store. Use the Firefox sign-in, or export EAB_SESSION in your shell.
      homeManagerModules.default =
        {
          config,
          lib,
          pkgs,
          ...
        }:
        let
          cfg = config.programs.tas;
          # Where `config_dir()` in src/client.rs looks: ~/Library/Application Support on macOS,
          # $XDG_CONFIG_HOME elsewhere.
          configFiles =
            files:
            let
              isDarwin = pkgs.stdenv.hostPlatform.isDarwin;
              under = dir: lib.mapAttrs' (n: v: lib.nameValuePair "${dir}/${n}" v) files;
            in
            {
              # Both options are always set (gated by mkIf) so the module system doesn't have to
              # evaluate `pkgs` to know which options this module defines.
              home.file = lib.mkIf isDarwin (under "Library/Application Support/tutor_appointment_filler");
              xdg.configFile = lib.mkIf (!isDarwin) (under "tutor_appointment_filler");
            };
          toValue = v: if lib.isBool v then lib.boolToString v else toString v;
          env = lib.filterAttrs (_: v: v != null) (
            {
              EAB_USER_ID = cfg.userId;
            }
            // cfg.settings
          );
        in
        {
          options.programs.tas = {
            enable = lib.mkEnableOption "tas, a terminal UI for filling in EAB Navigate appointment summaries";

            package = lib.mkOption {
              type = lib.types.package;
              default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
              defaultText = lib.literalExpression "tas.packages.\${system}.default";
              description = "The tas package to install.";
            };

            userId = lib.mkOption {
              type = with lib.types; nullOr (either str int);
              default = null;
              example = "1234567";
              description = "Your EAB user id, written to the .env file as EAB_USER_ID.";
            };

            settings = lib.mkOption {
              type =
                with lib.types;
                attrsOf (oneOf [
                  str
                  int
                  bool
                ]);
              default = { };
              example = {
                EAB_BASE_URL = "https://shu.campus.eab.com";
                EAB_FIREFOX = true;
                EAB_DST_FIX = true;
              };
              description = ''
                Other variables for the .env file. See the README for what's available.
                Variables set in the environment still override these.
              '';
            };

            defaults = lib.mkOption {
              type = with lib.types; nullOr (listOf str);
              default = null;
              example = [
                "Worked on homework problems"
                "Reviewed for the exam"
              ];
              description = ''
                Canned summaries for the `d` key, written to defaults.txt. When null, the
                built-in list is used.
              '';
            };
          };

          config = lib.mkIf cfg.enable (
            lib.mkMerge [
              {
                assertions = [
                  {
                    assertion = !(cfg.settings ? EAB_SESSION);
                    message = "programs.tas.settings.EAB_SESSION would put your session cookie in the world-readable /nix/store. Use the Firefox sign-in or export EAB_SESSION in your shell instead.";
                  }
                ];

                home.packages = [ cfg.package ];
              }
              (configFiles (
                lib.optionalAttrs (env != { }) {
                  ".env".text = lib.concatStrings (lib.mapAttrsToList (k: v: "${k}=${toValue v}\n") env);
                }
                // lib.optionalAttrs (cfg.defaults != null) {
                  "defaults.txt".text = lib.concatMapStrings (s: "${s}\n") cfg.defaults;
                }
              ))
            ]
          );
        };
    }
    // flake-utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = nixpkgs.legacyPackages.${system};
        lib = pkgs.lib;
        manifest = (lib.importTOML ./Cargo.toml).package;
      in
      {
        packages.default = pkgs.rustPlatform.buildRustPackage {
          pname = manifest.name;
          version = manifest.version;
          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./src
              ./defaults.txt
            ];
          };
          cargoLock.lockFile = ./Cargo.lock;
          nativeBuildInputs = [ pkgs.pkg-config ];
          buildInputs = [ pkgs.aws-lc ];
          meta = {
            description = "Terminal UI for filling in EAB Navigate appointment summaries";
            mainProgram = "tas";
            platforms = lib.platforms.unix;
          };
        };

        apps.default = flake-utils.lib.mkApp { drv = self.packages.${system}.default; };

        devShells.default = pkgs.mkShell {
          packages = with pkgs; [
            cargo
            rustc
            rustfmt
            clippy
            rust-analyzer
          ];
        };
      }
    );
}
