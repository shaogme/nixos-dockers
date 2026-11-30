{ system ? builtins.currentSystem
, name ? "base"
}:
let
  sources = import ./npins;
  pkgs = import sources.nixpkgs { inherit system; config.allowUnfree = true; };
  builder = import ../../modules { inherit pkgs sources system; };
  image = builder.buildImage {
    modules = [
      {
        docker.name = pkgs.lib.mkDefault name;
      }
    ];
  };
in
{
  role = "runtime";
  outputs = [ name ];
  meta = {
    role = "runtime";
    outputs = [ name ];
  };
  ${name} = image;
}
