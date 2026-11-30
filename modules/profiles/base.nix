{ config, lib, pkgs, ... }:
{
  options.profiles.base = {
    enable = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Enable the shared NixOS container runtime packages and compatibility libraries.";
    };
  };

  config = lib.mkIf config.profiles.base.enable {
    environment.runtimeLibraries = with pkgs; [
      glibc
      stdenv.cc.cc.lib
      zlib
      openssl
      icu
      libsecret
      util-linux
      libxml2
      libuv
      acl
    ];

    environment.systemPackages = with pkgs; [
      # Container runtime and shell essentials
      bashInteractive
      coreutils
      findutils
      gnugrep
      gnused
      gawk
      gnutar
      gzip
      which
      xz
      cacert
      diffutils
      procps
      util-linux

      # Nix and FHS compatibility for IDE servers and unpatched binaries
      nix
      nix-ld
    ] ++ lib.optionals config.services.openssh.enable [
      openssh
    ];
  };
}
