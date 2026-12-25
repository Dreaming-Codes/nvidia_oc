{ pkgs ? import <nixpkgs> {} }:

pkgs.mkShell {
  nativeBuildInputs = [ pkgs.pkg-config ];
  buildInputs = with pkgs; [ libxcb libxkbcommon wayland ];
  LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath (with pkgs; [
    libxcb libxkbcommon wayland vulkan-loader
  ]) + ":/run/opengl-driver/lib";
}
