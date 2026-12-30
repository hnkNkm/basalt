# basalt SDK ガイド

basalt のリング3 ランタイム `ulib` を使って、リポジトリ外の独立した Cargo プロジェクトから
ELF をビルドし、イメージへ投入・実行するための手順です。完全な動く例は
[`examples/hello-sdk/`](../examples/hello-sdk/) にあり、`scripts/build.sh` と
`scripts/test.sh` の kern シャードで実際にビルド・実行されています。

ABI の仕様は [`docs/abi.md`](abi.md)、設計方針と非目標は
[`docs/design.md`](design.md) を参照してください。

## 1. 前提

- **推奨: Nix devShell**。リポジトリルートで `nix develop` に入ります。devShell には
  `rustc` (stable)、`rust-src`、`llvm-tools`、QEMU、mtools、dosfstools、python3、gawk が
  入っており、`OVMF_CODE`/`OVMF_VARS` と `RUSTC_BOOTSTRAP=1` が export されます。
- **自前の rustup 環境**: nightly 相当のツールチェーン (または stable +
  `RUSTC_BOOTSTRAP=1`) に `rust-src` と `llvm-tools` コンポーネントを追加します。
  `build-std` とカスタムターゲットを使うため、nightly Cargo では不要ですが stable では
  `RUSTC_BOOTSTRAP=1` 相当の環境変数が必要です。
- `x86_64-user` は basalt 独自のターゲットです。`build-std = ["core", "compiler_builtins", "alloc"]`
  でコアライブラリをターゲット向けにビルドします。
- `ulib` は `crates/ulib` にあり、依存は `common` だけです (`tls` には依存しません)。
  外部プロジェクトからは `ulib = { path = "…/crates/ulib" }` の path 依存で使います。

## 2. 最小プロジェクト構成

`examples/hello-sdk/` がテンプレートです。独立プロジェクトはリポジトリの workspace に
属さず、自前の `[workspace]` を持ちます。

```text
myapp/
  Cargo.toml             # [workspace]、ulib への path 依存、[profile.release] panic = "abort"
  .cargo/config.toml     # ターゲット・リンカ・RUST_TARGET_PATH・build-std
  x86_64-user.json       # user/x86_64-user.json のコピー
  link.ld                # user/link.ld のコピー
  src/main.rs            # #![no_std] #![no_main] の _start
```

`Cargo.toml` の要点:

```toml
[package]
name = "myapp"
version = "0.1.0"
edition = "2021"

[workspace]

[dependencies]
ulib = { path = "../../crates/ulib" }

[profile.release]
panic = "abort"
```

`.cargo/config.toml` の要点 (`examples/hello-sdk/.cargo/config.toml` と同内容):

```toml
[build]
target = "x86_64-user"

[target.x86_64-user]
rustflags = [
  "-Zunstable-options",
  "-C", "force-frame-pointers=yes",
  "-Z", "stack-protector=strong",
  "-C", "link-arg=-Tlink.ld",
]

[env]
RUST_TARGET_PATH = { value = ".", relative = true }
RUSTC_BOOTSTRAP = "1"

[unstable]
build-std = ["core", "compiler_builtins", "alloc"]
```

`RUST_TARGET_PATH` の `.` はプロジェクトルートです。`link-arg=-Tlink.ld` は
プロジェクトルートの `link.ld` を指すので、**プロジェクトルートから `cargo` を実行**して
ください。`x86_64-user.json` と `link.ld` はリポジトリの `user/x86_64-user.json` /
`user/link.ld` のコピーです。ターゲット/リンカ規約を変更したら同期してください。

`src/main.rs` は既存のユーザプログラムと同じ規約で、`_start` を定義します:

```rust
#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{arg, exit, getpid, getppid, getrandom, puts, Line};

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    puts("myapp: start\n");
    // argc / argv / getpid() / getppid() / getrandom() など
    exit(0)
}
```

`ulib` が `#[panic_handler]` と `#[global_allocator]` (brk 上のフリーリスト) を提供するので、
アプリ側で定義しません。`alloc` は `ulib::alloc` (再エクスポート) を使います。
`memcpy`/`memmove`/`memset`/`memcmp`/`bcmp` も `ulib` が提供します。`-Z stack-protector=strong`
でビルドする場合も `ulib` が `__stack_chk_guard` (固定の非秘密値) と `__stack_chk_fail`
(標準エラーに `stack smashing detected` を出して終了コード 101) を提供するので、アプリ側で
シンボルを定義する必要はありません。

## 3. ビルド

リポジトリの Nix devShell 内で:

```sh
cd examples/hello-sdk
cargo build --release
```

または devShell の外から:

```sh
cd examples/hello-sdk
nix develop -c cargo build --release
```

`.cargo/config.toml` がターゲットを `x86_64-user` に設定しているので `--target` は不要です。
明示する場合は `cargo build --release --target x86_64-user` でも同じです。
成果物は `target/x86_64-user/release/hello-sdk` です。自前の rustup stable 環境では
`RUSTC_BOOTSTRAP=1 cargo build --release` としてください (nightly なら不要)。

`examples/hello-sdk` はリポジトリの workspace メンバーではありません。リポジトリの
`.cargo/config.toml` にある user 用リンカ設定は `user/build.rs` がパッケージ相対の絶対
パスで渡す構成なので、ネストした example に `-Tuser/link.ld` は漏れません。

## 4. 成果物と ELF の制約

カーネルのローダ (`kcore/src/elf.rs::parse`) は次を検証します。リンカスクリプト
`link.ld` は `0x400000` に配置し、`ENTRY(_start)` を設定します。

- ELF64、little-endian、`ET_EXEC`、`EM_X86_64`(動的リンク/PIE 不可)
- `PT_LOAD` セグメントが 1 個以上。プログラムヘッダは最大 64 個
- 各 `PT_LOAD` について:
  - W^X: 書き込み可能かつ実行可能 (`p_flags & 3 == 3`) は拒否
  - `p_filesz <= p_memsz`、`p_memsz > 0`
  - `p_vaddr` は 4 KiB 境界に整列
  - `p_vaddr + p_memsz` は `USER_TOP` (`0x0000_8000_0000_0000`) 未満
  - ファイル範囲は実ファイル長以内
  - mmap ウィンドウ `[0x10_0000_0000, 0x20_0000_0000)` と重ならない
  - セグメント同士はページ単位で重ならない
- 合計マップページ数は 16384 ページ (64 MiB) 以下
- エントリポイントは `USER_TOP` 未満で、実行可能な `PT_LOAD` セグメント内

`link.ld` は `.text` / `.rodata` / `.data` / `.bss` を 4 KiB 境界で配置します。
`scripts/install-app.sh` も ELF ヘッダと W^X の粗チェックを行いますが、完全な検証は
カーネルが `run`/`spawn`/`exec` 時に行います。

## 5. 既存イメージへの投入 (`scripts/install-app.sh`)

ビルド済み ELF を既存の `build/os.img` の FAT ルートへ入れるには:

```sh
scripts/install-app.sh <elf-path> [in-image-name]
```

例:

```sh
scripts/install-app.sh examples/hello-sdk/target/x86_64-user/release/hello-sdk TESTAPP
```

- `build/os.img` が必要です。無ければ先に `nix develop -c scripts/build.sh` を実行します。
- ELF の存在、magic、64-bit、little-endian、`ET_EXEC`、`EM_X86_64`、PT_LOAD の W^X を
  検査します。
- **イメージ内の名前**:
  - 第 2 引数を省略した場合は ELF の basename を ASCII 大文字化し、`.ELF` で終わらなければ
    `.ELF` を付けます (例: `hello-sdk` → `HELLO-SDK.ELF`)。
  - 8.3 に収まらない名前は VFAT LFN としてそのまま許可します (kernel の VFS は LFN を
    読めます)。
  - 第 2 引数を指定した場合はその名前をそのまま使います (大文字化や拡張子付加はしません。
    例: `TESTAPP` → `::/TESTAPP`)。
  - 空、`/` を含む名前、制御文字 (0x00–0x1F / 0x7F)、`.`/`..`、255 バイト超は拒否します。
- `mcopy -o -i build/os.img <elf> ::<name>` でコピーし、`mdir` で存在を確認して実行方法を
  表示します。
- **注意**: `scripts/build.sh` は `build/os.img` を丸ごと作り直すため、`install-app.sh` で
  入れたファイルは消えます。恒久的に含める場合は次節の manifest に登録してください。

### ゲストでの実行

- ユーザ空間シェル `sh.elf` から: `/<name>` (例: `/TESTAPP`、`/HELLO-SDK.ELF`)。
  名前が `.ELF` で終わる場合は拡張子なしの `HELLO-SDK` でも FAT ルートの
  ケース非依存検索で見つかります。
- カーネルシェルから: `> run <name>` (例: `> run TESTAPP`、`> run HELLO-SDK.ELF`)。
- カーネルシェルの `run` はバッチ内の全プロセスが終わるまで待ちます。既にプロセスが
  動いていると `run: a process is already running` になります。

## 6. ベースイメージへの登録 (manifest)

base image の内容と FAT 上の作成順は `image/manifest` が唯一の宣言です。1 行は
`class in-image-name source` で、class は `kernel` / `app` / `service` / `data` です。
現在は 162 エントリで、`examples/hello-sdk` は

```text
app       HELLO_SDK.ELF               build/esp/hello-sdk.elf
```

として登録されています。このイメージ名は `HELLO_SDK.ELF` (アンダースコア) なので、
カーネルシェルでは `> run HELLO_SDK.ELF`、sh では `/HELLO_SDK.ELF` で起動します
(クイック投入の既定名は basename 由来の `HELLO-SDK.ELF` でハイフンです)。
`scripts/build.sh` は `examples/hello-sdk` を独立 Cargo
プロジェクトとしてビルドし、`build/esp/hello-sdk.elf` にコピーしてから manifest の
staging/mcopy を行います (このソースは build.sh 内で特殊扱い)。`scripts/manifest_check.py`
が manifest と `mdir -b` の順序・内容を検査し、`scripts/test.sh` が QEMU 前に実行します。

- **リポジトリ内の通常アプリ**: `user/Cargo.toml` に `[[bin]]`、`user/src/bin/<name>.rs`、
  `image/manifest` に `app NAME.ELF build/esp/<name>.elf` を追加します。`build.sh` は
  `build/esp/<bin>.elf` を `target/x86_64-user/release/<bin>` からコピーします。
- **外部プロジェクトのアプリ**: そのプロジェクトで ELF をビルドし、`build/esp/<name>.elf`
  へステージする行を `scripts/build.sh` に追加してから manifest に登録します
  (`examples/hello-sdk` と同じ形)。手元の試作には `scripts/install-app.sh` を使うのが
  簡単です。`app`/`service` の `source` は現状 `build/esp/<name>.elf` に限ります。外部パス
  (`examples/...` など) を source 列に直接書く案は、cargo 出力の staging と
  `--strip-debug`、`manifest_check.py` の「source 列 = staged 入力」契約が複雑になるため
  見送りました (`docs/design.md` §6)。
- **データファイル**: `data NAME source` を manifest に追加します (`source` は任意の
  リポジトリ相対パスで、`scripts/...` のような既存ファイルを直接 mcopy します)。
- 追加後は `nix develop -c scripts/build.sh` と
  `python3 scripts/manifest_check.py build/os.img image/manifest` で確認します。

## 7. サービス化 (`/SERVICES.TXT` + supervisor)

`supervisor.elf` は固定テーブルのサービス管理で、`/SERVICES.TXT` を読みます:

```text
NAME=CMD [ARGS...]
```

- 空行と `#` 行は無視。最大 8 サービス、1 サービス最大 6 argv トークン、名前は最大 15
  バイト、各トークンは NUL 込み 64 バイト未満です。9 個目以降の有効な定義は無視し、
  `supervisor: too many services (max 8)` を 1 回出力します (先頭 8 サービスは起動します)。
- 最初のトークン (`CMD`) が `/` で始まらない場合はルート基準 (`/CMD`) として解釈されます。
  例: `MYSVC=/MYSVC.ELF`、`NETD=/netd.elf daemon`。
- 設定が無い/空の場合は既定の `NETD=/netd.elf daemon` にフォールバックします。
- 起動時に各サービスを `spawn` し、終了を検知すると `supervisor: restart <name> (status N)`
  を出して 1–2 秒の有界 backoff で再起動します。SIGTERM/SIGINT で全子に SIGTERM→2 秒→
  SIGKILL して `supervisor: exit` で終了します。
- 起動時の自動実行は opt-in です。ルートの `/CONFIG.TXT` に `SUPERVISOR=1` を追加すると、
  対話シェルが `/SUPERVISOR.ELF` を新しい背景プロセスグループで起動し、シェル終了時に
  停止・回収します。既定の `CONFIG.TXT` は `CONFIG=ok` のみで supervisor は起動しません。
- サービス ELF はルートに配置します (`scripts/install-app.sh` か manifest の `service`/`app`
  エントリ)。`/SERVICES.TXT` と `/CONFIG.TXT` は manifest の `data` エントリ
  (`scripts/services.txt`、`scripts/config.txt`) で差し替えられます。

## 8. 制約と予算

- **プロセス**: 全システムで最大 16 スロット (`MAX_PROCS`)。シェルジョブ表は 16。
  カーネルシェルの `run` は最大 16 ファイルを同時起動します。
- **メモリ**:
  - テストゲートの frames 予算は `meminfo` の checkpoint で used ≤ 2048 frames (8 MiB、
    framebuffer は別枠)。フレームバッファは 1280×800 で約 4 MiB を別に計上します。
  - ユーザヒープ (`brk`) は `0x2000_0000` から 64 MiB のウィンドウ。初回タッチで
    デマンドマップし、プロセス終了時に全ページを解放します。
  - ユーザスタックはトップ `0x7ffff000`、初期 2 ページ (8 KiB)、最大 64 ページ追加
    (合計 264 KiB) まで下方向に成長します。
  - 匿名 `mmap` は `[0x10_0000_0000, 0x20_0000_0000)` の 64 GiB ウィンドウ。プロセスごと
    最大 256 MiB、VMA テーブルは 16 エントリ、`PROT_READ` または
    `PROT_READ|PROT_WRITE` のみ (`PROT_EXEC` 不可)。
  - イメージの合計マップは 64 MiB (16384 ページ) 以下。
- **fd**: プロセスごとに 0..63 の 64 個 (`MAX_FDS`)。
- **引数**: `argc <= 16`、各引数は NUL 込み 256 バイト以下、合計 4096 バイト以下。
- **共有メモリ**: オブジェクトは全体で最大 8 個、プロセスごとに開けるハンドルは最大 4 個、
  1 オブジェクトは 1 MiB (256 ページ) 以下。
- **pty**: 2 ペアまで。
- **実行モデル**: no libc、動的リンク/共有ライブラリなし。プロセスと `fork`/`spawn`/`exec`、
  P15 の `clone`/`futex`/`set_tls`/`exit_group` スレッドを使えます。シグナルは
  `docs/abi.md` の対応集合のみ。スタックカナリアは全 ELF で有効で、破壊時は
  `stack smashing detected` + 終了コード 101 です。
- **ABI 安定性**: ABI v2。既存 syscall 番号の意味は変えず、追加は新番号/新構造体で行う
  方針です。詳細は [`docs/abi.md`](abi.md)。

## 9. 典型的なエラーと対処

| 症状 | 原因と対処 |
|---|---|
| `run: invalid ELF (<reason>): '<path>'` | ローダの検証失敗。`<reason>` は `not a 64-bit ELF`、`not an x86_64 executable`、`writable and executable segment`、`segment not page aligned`、`segment above user space`、`segment overlaps the mmap window`、`overlapping PT_LOAD segments`、`image too large`、`no PT_LOAD segments`、`entry point not in an executable segment`、`too many program headers` など。`link.ld`/`x86_64-user.json`/`-C link-arg=-Tlink.ld` と `panic = "abort"` を確認する。 |
| `run: no such file: '<path>'` | イメージ内の名前/パスが違う。`mdir -i build/os.img ::` でルートを確認する。 |
| `run: a process is already running` | カーネルシェルから `run` したとき、既に別プロセス (sh や常駐サービス) が生存している。終了させてから実行する。 |
| `run: too many processes (max 16)` / `run: no free process slot` | プロセススロットが上限。常駐プロセスを減らす。 |
| `run: out of frames` | フレーム不足。大きな mmap/ヒープ/イメージを減らす。 |
| `run: '<path>' exited with status N` | プログラムが非 0 で終了した。`128 + signal` や `128 + 例外番号` (ページフォルト 142 など) も含む。 |
| `panic` + status 101 | `ulib` のパニックハンドラ。OOM (64 MiB ヒープ超過) や明示的 panic。スタック/ヒープ/panic 経路を見直す。 |
| `stack smashing detected` + status 101 | `-Z stack-protector=strong` のカナリア検査失敗 (`__stack_chk_fail`)。ローカル配列やアドレスを取ったローカル変数の範囲外書き込みを確認する。 |
| `process: fault` | リング3 の不正アクセス (未マップ/書き込み禁止/特権)。ポインタとバッファ範囲を確認する。 |
| `sh: <cmd>: not found` | 名前解決失敗。`/NAME` で絶対パス指定するか、名前が `.ELF` で終わることを確認する。 |
| `install-app: not an ET_EXEC ELF` / `not an x86_64 ELF` など | ビルドターゲット/プロファイルが違う。`x86_64-user` ターゲット、`ET_EXEC`、静的リンクでビルドする。 |
| `install-app: writable and executable PT_LOAD segment (W^X)` | セグメントが W+X。`link.ld` のセクション配置と rustflags を見直す。 |
| `install-app: build/os.img is missing` | 先に `nix develop -c scripts/build.sh` を実行する。 |
| リンク時 `cannot find linker script ...` / `could not find specification for target "x86_64-user"` | プロジェクトルート以外から `cargo` を実行したか、`.cargo/config.toml` の `RUST_TARGET_PATH`/`link-arg` が違う。プロジェクトルートから実行する。 |
| `build-std` が効かず `can't find crate for core` | stable ツールチェーンで `RUSTC_BOOTSTRAP=1` が無い、または `rust-src` が無い。devShell に入るか、`RUSTC_BOOTSTRAP=1` と `rust-src` を用意する (nightly なら不要)。 |

## 10. 非目標

`docs/design.md` §2 のとおり、basalt は Linux/POSIX のバイナリ/ソース互換、libc、動的
リンク/共有ライブラリ、マルチユーザ、GUI ツールキット、パッケージマネージャ、既存アプリの
移植、X11/Wayland、フルマイクロカーネル化、object store/capability への全面書き換えを
目標にしません。ABI も POSIX/libc 互換のための拡張は行いません。
