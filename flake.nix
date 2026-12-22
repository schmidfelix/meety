{
  description = "Meety: Meeting-Notizen aus Hex-Transkripten";

  # unstable, weil Rune genau Rust 1.99.1 verlangt und nixpkgs-26.05 noch 1.95 führt.
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs = { nixpkgs, ... }:
    let
      pkgs = nixpkgs.legacyPackages.aarch64-darwin;
    in
    {
      devShells.aarch64-darwin.default = pkgs.mkShell {
        packages = with pkgs; [ rustc cargo clippy rustfmt rust-analyzer ];
        # macOS gibt Programmen, die gegen ein älteres SDK gelinkt sind, den alten Fensterrahmen.
        buildInputs = [ pkgs.apple-sdk_27 ];
        RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
      };
    };
}
