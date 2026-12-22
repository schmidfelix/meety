{
  description = "Meety: meeting notes from Hex transcripts";

  # unstable, because Rune requires exactly Rust 1.99.1 and nixpkgs-26.05 still has 1.95.
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs = { nixpkgs, ... }:
    let
      pkgs = nixpkgs.legacyPackages.aarch64-darwin;
    in
    {
      devShells.aarch64-darwin.default = pkgs.mkShell {
        packages = with pkgs; [ rustc cargo clippy rustfmt rust-analyzer ];
        # macOS gives programs linked against an older SDK the old window frame.
        buildInputs = [ pkgs.apple-sdk_27 ];
        RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
      };
    };
}
