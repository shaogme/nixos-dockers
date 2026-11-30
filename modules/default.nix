{ pkgs
, sources ? null
, system ? pkgs.system
}:
let
  lib = pkgs.lib;

  coreModules = [
    ./core/docker.nix
    ./core/system.nix
    ./core/environment.nix
    ./core/runtime.nix
    ./profiles/base.nix
    ./profiles/podman.nix
  ];

  evalContainer = { modules ? [ ], specialArgs ? { } }:
    lib.evalModules {
      modules = coreModules ++ modules;
      specialArgs = { inherit pkgs sources system; } // specialArgs;
    };

  buildImage = { modules ? [ ], specialArgs ? { } }:
    (evalContainer {
      inherit specialArgs;
      modules = [
        {
          docker.role = "runtime";
          docker.includeNixDB = true;
          docker.environmentPath = "/nix/var/nix/profiles/default/bin:/bin:/usr/bin:/usr/local/bin";
          docker.entrypoint = [ "/usr/bin/container-init" "run" "--" ];
          runtime.enable = true;
          profiles.base.enable = true;
          system.enable = true;
          environment.enable = true;
          services.openssh.enable = lib.mkDefault false;
        }
      ] ++ modules;
    }).config.docker.build;

  buildEngineImage = { name ? "podman", modules ? [ ], specialArgs ? { } }:
    (evalContainer {
      inherit specialArgs;
      modules = [
        {
          docker.name = lib.mkDefault name;
          docker.role = "engine";
          docker.includeNixDB = false;
          docker.environmentPath = "/usr/bin:/bin";
          docker.entrypoint = [ "/usr/local/bin/podman-engine-entrypoint" ];
          runtime.enable = false;
          profiles.base.enable = false;
          system.enable = false;
          environment.enable = false;
          services.openssh.enable = false;
          profiles.podman.enable = true;
        }
      ] ++ modules;
    }).config.docker.build;

in
{
  inherit coreModules evalContainer buildImage buildEngineImage;
}
