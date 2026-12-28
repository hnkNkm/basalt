{
  description = "Rust hobby OS dev environment (aarch64-darwin / x86_64-linux)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, rust-overlay }:
    let
      systems = [ "aarch64-darwin" "x86_64-linux" ];

      # f: system -> pkgs -> value
      forAllSystems = f:
        nixpkgs.lib.genAttrs systems (system:
          f system (import nixpkgs {
            inherit system;
            overlays = [ rust-overlay.overlays.default ];
          }));

      # nixpkgs の OVMF はホストアーキ向けにビルドされる (aarch64-darwin では
      # AAVMF)。aarch64-darwin では X64 版 OVMF を edk2 でクロスビルドする
      # (darwin では CLANGPDB ツールチェーン)。x86_64-linux では nixpkgs の
      # OVMF がそのまま X64 版になる。
      ovmfX64 = pkgs: pkgs.stdenv.mkDerivation (final: {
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
      devShells = forAllSystems (system: pkgs:
        let
          # ビルドターゲット (x86_64 UEFI / bare-metal) 用ツールチェーン
          rustToolchain = pkgs.rust-bin.stable.latest.default.override {
            targets = [ "x86_64-unknown-uefi" "x86_64-unknown-none" ];
            # llvm-tools は rust-lld / llvm-objcopy 等を提供
            extensions = [ "rust-src" "llvm-tools" ];
          };

          ovmf =
            if system == "x86_64-linux"
            then pkgs.OVMF.fd
            else ovmfX64 pkgs;
        in {
          default = pkgs.mkShell {
            packages = [
              rustToolchain
              pkgs.qemu # qemu-system-x86_64 (TCG で動作)
              ovmf # UEFI ファームウェア (X64)
              pkgs.mtools # mformat / mcopy で FAT イメージ作成
              pkgs.dosfstools # fsck.fat -n でディスクイメージを検証 (test.sh)
              pkgs.coreutils # timeout
              pkgs.python3 # scripts/udp_host.py
              pkgs.gawk # scripts/test.sh / udp_host の awk
            ];

            shellHook = if system == "x86_64-linux" then ''
              export OVMF_CODE="${ovmf.firmware}"
              export OVMF_VARS="${ovmf.variables}"
              export RUSTC_BOOTSTRAP=1
              echo "OVMF_CODE=$OVMF_CODE"
              echo "OVMF_VARS=$OVMF_VARS"
            '' else ''
              export OVMF_CODE="${ovmf.fd}/FV/OVMF_CODE.fd"
              export OVMF_VARS="${ovmf.fd}/FV/OVMF_VARS.fd"
              export RUSTC_BOOTSTRAP=1
              echo "OVMF_CODE=$OVMF_CODE"
              echo "OVMF_VARS=$OVMF_VARS"
            '';
          };
        });
    };
}
