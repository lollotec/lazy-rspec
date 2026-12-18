{
  description = "lazy-rspec: run only the RSpec files whose traced inputs changed";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      # The tracer is built on seccomp user notifications, so Linux only.
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      version = (nixpkgs.lib.importTOML ./Cargo.toml).package.version;
    in
    {
      packages = forAllSystems (
        pkgs:
        let
          inherit (pkgs) lib;

          # The supervisor: the Rust binary that traces, hashes and caches.
          supervisor = pkgs.rustPlatform.buildRustPackage {
            pname = "lazy-rspec-supervisor";
            inherit version;
            src = lib.fileset.toSource {
              root = ./.;
              fileset = lib.fileset.unions [
                ./Cargo.toml
                ./Cargo.lock
                ./src
                ./tests
              ];
            };
            cargoLock.lockFile = ./Cargo.lock;
            # nixpkgs has crates that wrap C libraries link the packaged
            # library instead of building their own copy, and they find it
            # through pkg-config: AWS-LC for the AWS SDK's TLS, and zstd.
            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = [
              pkgs.aws-lc
              pkgs.zstd
            ];
            # The end-to-end tests trace real Ruby processes, which the
            # build sandbox neither provides nor permits. `nix develop`
            # followed by `cargo test` runs them.
            doCheck = false;
            meta.mainProgram = "lazy-rspec";
          };

          # The supervisor together with the Ruby fork server, as one
          # `lazy-rspec` command.
          #
          # The fork server has to run in the project's own Ruby, with the
          # project's gems, so it is started with whichever `ruby` is on
          # PATH (under `bundle exec`, the bundle's). Set
          # LAZY_RSPEC_RUNNER_ARGV, one argument per line, to override.
          lazy-rspec = pkgs.stdenvNoCC.mkDerivation {
            pname = "lazy-rspec";
            inherit version;
            src = lib.fileset.toSource {
              root = ./.;
              fileset = lib.fileset.unions [
                ./lib
                ./exe/lazy-rspec-runner
              ];
            };
            dontBuild = true;
            installPhase = ''
              runHook preInstall
              mkdir -p $out/bin $out/share/lazy-rspec
              cp -r lib exe $out/share/lazy-rspec/
              cat > $out/bin/lazy-rspec <<EOF
              #!${pkgs.runtimeShell}
              if [ -z "\''${LAZY_RSPEC_RUNNER_ARGV:-}" ]; then
                export LAZY_RSPEC_RUNNER_ARGV="ruby
              -I$out/share/lazy-rspec/lib
              $out/share/lazy-rspec/exe/lazy-rspec-runner"
              fi
              exec ${lib.getExe supervisor} "\$@"
              EOF
              chmod +x $out/bin/lazy-rspec
              runHook postInstall
            '';
            meta = {
              description = "Run only the RSpec files whose traced inputs changed";
              homepage = "https://github.com/lollotec/lazy-rspec";
              license = lib.licenses.mit;
              platforms = systems;
              mainProgram = "lazy-rspec";
            };
          };
        in
        {
          inherit supervisor lazy-rspec;
          default = lazy-rspec;
        }
      );

      apps = forAllSystems (pkgs: {
        default = {
          type = "app";
          program = pkgs.lib.getExe self.packages.${pkgs.stdenv.hostPlatform.system}.default;
          meta.description = "Run only the RSpec files whose traced inputs changed";
        };
      });

      # Everything needed to build and test: `cargo test` and `rspec` both
      # work in this shell once `bundle install` has been run.
      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ self.packages.${pkgs.stdenv.hostPlatform.system}.supervisor ];
          packages = [
            pkgs.clippy
            pkgs.rustfmt
            pkgs.rust-analyzer
            pkgs.ruby_3_4
            # For gems with native extensions: the Rails test needs
            # sqlite3, and psych builds against libyaml.
            pkgs.pkg-config
            pkgs.sqlite
            pkgs.libyaml
          ];
          # Keep gems out of the Nix store and out of the home directory.
          shellHook = ''
            export GEM_HOME="$PWD/.gems"
            export PATH="$GEM_HOME/bin:$PATH"
          '';
        };
      });

      checks = forAllSystems (pkgs: {
        inherit (self.packages.${pkgs.stdenv.hostPlatform.system}) supervisor lazy-rspec;
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt-rfc-style);
    };
}
