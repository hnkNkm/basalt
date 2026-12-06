{
  description = "Rust hobby OS dev environment (aarch64-darwin host)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, rust-overlay }:
    let
      system = "aarch64-darwin";
      pkgs = import nixpkgs {
        inherit system;
        overlays = [ rust-overlay.overlays.default ];
      };
      # ビルドターゲット (x86_64 UEFI / bare-metal) 用ツールチェーン
      rustToolchain = pkgs.rust-bin.stable.latest.default.override {
        targets = [ "x86_64-unknown-uefi" "x86_64-unknown-none" ];
        # llvm-tools は rust-lld / llvm-objcopy 等を提供
        extensions = [ "rust-src" "llvm-tools" ];
      };

      # nixpkgs の OVMF はホストアーキ (aarch64) 向け AAVMF を作るため、
      # X64 版 OVMF を edk2 でクロスビルドする。darwin では CLANGPDB
      # ツールチェーンを使う。
      ovmfX64 = pkgs.stdenv.mkDerivation (final: {
        pname = "ovmf-x64";
        version = pkgs.edk2.version;
        src = pkgs.edk2.src;
        outputs = [ "out" "fd" ];
        nativeBuildInputs = [
          pkgs.edk2
          (pkgs.python3.withPackages (ps: [ ps.tkinter ]))
          pkgs.nasm
          pkgs.acpica-tools
          pkgs.util-linux
          pkgs.bc
          pkgs.lld
          pkgs.llvm
          pkgs.libuuid
          pkgs.llvmPackages.bintools
        ];
        hardeningDisable = [ "format" "stackprotector" "pic" "fortify" "relro" ];
        env = {
          CLANG_BIN = "";
          NASM_PREFIX = "";
          GCC_BIN = "";
          PYTHON_COMMAND = "python3";
          # clang ラッパの注入フラグが X64 windows-msvc ターゲットと衝突するため
          NIX_CFLAGS_COMPILE = "-Qunused-arguments";
        };
        prePatch = ''
          rm -rf BaseTools
          ln -sv ${pkgs.edk2}/BaseTools BaseTools
        '';
        configurePhase = ''
          export WORKSPACE="$PWD"
          . ${pkgs.edk2}/edksetup.sh BaseTools
        '';
        buildPhase = ''
          build -a X64 -b RELEASE -t CLANGPDB -p OvmfPkg/OvmfPkgX64.dsc \
            -n $NIX_BUILD_CORES -D FD_SIZE_4MB -D NETWORK_IP6_ENABLE=TRUE
        '';
        installPhase = ''
          mv -v Build/*/* $out
          runHook postInstall
        '';
        postInstall = ''
          mkdir -vp $fd/FV
          mv -v $out/FV/OVMF_{CODE,VARS}.fd $fd/FV
        '';
      });
    in
    {
      devShells.${system}.default = pkgs.mkShell {
        packages = [
          rustToolchain
          pkgs.qemu # qemu-system-x86_64 (TCG で動作)
          ovmfX64 # UEFI ファームウェア (X64, 4MB)
          pkgs.mtools # mformat / mcopy で FAT イメージ作成
          pkgs.dosfstools # fsck.fat -n でディスクイメージを検証 (test.sh)
          pkgs.coreutils # timeout
        ];

        shellHook = ''
          export OVMF_CODE="${ovmfX64.fd}/FV/OVMF_CODE.fd"
          export OVMF_VARS="${ovmfX64.fd}/FV/OVMF_VARS.fd"
          echo "OVMF_CODE=$OVMF_CODE"
          echo "OVMF_VARS=$OVMF_VARS"
        '';
      };
    };
}
