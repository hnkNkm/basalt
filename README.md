# os — スクラッチから書いた x86_64 ホビー OS

Rust でゼロから書いた x86_64 向けの小さな OS です。UEFI ブートローダ、オリジナルのカーネル（フレームアロケータ・ヒープアロケータ・割り込み・ドライバはすべて手書き）、フレームバッファ上の CUI シェルを持ちます。macOS (Apple Silicon) と x86_64 Linux の Nix 開発環境 + QEMU (TCG) でビルド・動作確認しています。CI は Ubuntu x86_64 の TCG で動きます。

設計思想・ロードマップは [`docs/design.md`](docs/design.md) を参照してください。

## 構成

```
boot/     UEFI ブートローダ (x86_64-unknown-uefi, uefi クレートのみ使用)
kernel/   フリースタンディングカーネル (x86_64-os 独自ターゲット, no_std)
kcore/    カーネルと共有する純粋ロジック (path / VMA / ELF 検証 / FAT の名前・BPB / VFS のマウント解決 / tmpfs の名前・ページ計算 / tty の termios/editor / sig のマスク計算 / ネットの checksum)。ホストで unit test
user/     リング3 プログラム (init のユーザシェル sh を含む, x86_64-user 独自ターゲット, no_std)
common/   boot・kernel・user で共有する BootInfo 構造体・アドレス定数・システムコール番号・fd/seek 定数
scripts/  build.sh / run.sh / test.sh / unit.sh / debug.sh / symbolize.sh / lint.sh
```

## ビルド・実行・テスト

```sh
# ビルド (build/os.img を作成)
nix develop -c scripts/build.sh

# ウィンドウ付きで対話実行
nix develop -c scripts/run.sh          # SMP=1 のように環境変数で CPU 数を変えられる (既定 4)。NET=0 で NIC なし (既定は virtio-net)。ACCEL=kvm で Linux の KVM (ホスト CPU 依存)

# ホスト側ユニットテスト (kcore, QEMU 不要。test.sh も最初に実行する)
nix develop -c scripts/unit.sh

# ヘッドレス自動テスト (5シャード。boot の後、残りを並列実行し、各 serial.log を検証)
nix develop -c scripts/test.sh
# 1シャードだけ (開発用): boot / kern / sh / fs / net
nix develop -c scripts/test.sh fs
# 同時実行数を制限 (0 = 全部同時。boot だけは常に単独)
JOBS=2 nix develop -c scripts/test.sh
```

`scripts/run.sh` は `build/os.img` がない場合にだけビルドするため、ソースを変更したら先に `scripts/build.sh` を実行してください。`build.sh` は `build/` を丸ごと作り直す (`build/VARS.fd` の NVRAM も初期化される)。イメージには 1 MiB を超えるファイルのテスト用に、awk で生成した 3 MiB の `BIG.BIN` (4 バイトずつ一意な 786432 語。ブロックの取り違えが比較で分かる) も置く。

FAT イメージの内容と作成順は `image/manifest` が唯一の宣言です。各行は `class in-image-name source` (class は `kernel`/`app`/`service`/`data`) で、親ディレクトリは最初に現れたファイルの位置で作られます。`scripts/build.sh` は source 列から kernel/app の staging も導出し、mcopy/mmd もこの manifest だけを読むので、app の追加で build.sh を編集する必要はありません。生成入力 `BIG.BIN` は `build/esp/big.bin`、`DEMO.TXT`/`long-file-name.txt` は `scripts/demo.txt` で、これらは明示的な入力です。親の `test.sh` は QEMU 前に `scripts/manifest_check.py --self-test` と本検査を実行します。本検査は `mdir -b` が返す FAT の作成順と manifest の順序、大文字小文字を含む LFN の綴りをソートせず比較し、app を差し替えたイメージの kernel class 全ファイルのバイト安定性を確認します (これは image の安定性の検査で、kernel に app code がないことの証明ではありません)。

起動時の設定はルートの固定 8.3 ファイル `CONFIG.TXT` を sh が読む (manifest の `data CONFIG.TXT scripts/config.txt`)。形式は 1 行 1 個の `NAME=value` で、空行と `#` 行は無視、値はクォート/展開なしの literal、未定義/長すぎる行は黙って無視、変数は子へ export しない。既定は `CONFIG=ok`。sh の起動時に読み、`echo config: $CONFIG` が `config: ok` になる。

`scripts/run.sh` (対話実行) で起動すると、カーネルは FAT 上に `SH.ELF` があれば起動時に自動でユーザ空間シェル `sh.elf` を init として起動し、そのまま `$ ` プロンプトに着地します (`[os] init: starting sh.elf` → `sh: type 'help' for commands, 'exit' for the kernel shell` → `$ `)。`exit` で sh を終了するとカーネルシェル (`> `) になり、`run sh.elf` で再び sh に入れます。`SH.ELF` がない、または読み込みに失敗した場合は 1 行メッセージを出してカーネルシェルから始まります。

`scripts/test.sh` も `ACCEL=kvm` を受け付けます（Linux のローカル用。SMEP/SMAP/UMIP と LAPIC 較正はホスト CPU 依存なので CI は TCG のままです）。`scripts/test.sh` は最初に `scripts/unit.sh` を実行します (kcore のホスト側 unit test。キャッシュ済みなら 1 秒未満)。現在は 71 テスト (doc-test 0) です。ここで失敗すると QEMU は起動しません。`test.sh` の集計行には `unit Ns` が出ます。

`test.sh` は QA を5つの独立した QEMU (`boot` / `kern` / `sh` / `fs` / `net`) に分割します。`build.sh` は1回だけ実行し、各シャードに `os.img` と `VARS.fd`、ホスト UDP ポート、シリアル/モニタ FIFO を複製します。`boot` (実時間との `sleep 3000`/`uptime` 検査) だけを単独で先に実行し、`sh` を含む残り4つを `JOBS` の範囲で並列にします。`sh` の `killt`/`kill` はシリアル入力で駆動するため、並列 TCG 起動と同時でも安定します。`SHARDS="fs net"` または引数でサブセットを選べ、`JOBS` で同時数を制限できます。`boot` は最後に `crash panic`、`kern` は最後に `crash fault` を実行して診断経路を検証します（`> crash ...` のマーカー以降だけを許し、それ以外のパニック/例外は今までどおり失敗）。各シャードのログは `build/shard-<名前>/serial.log` にあり、親がそれらを `serial.log` にまとめます。通常のシェルコマンドは COM1 へ1行ずつ書き込み (`-chardev pipe`)、PS/2 の `sendkey` は Ctrl-C・行キャンセル・stdin・Backspace の経路証明だけに残しています。ゲスト側の `scripts/t/*.sh` は `sh <file>` で実行され、対話時と同じ `$ コマンド` を表示します。

## ホスト側ユニットテスト (kcore)

`kcore/` はカーネルから使う純粋ロジックだけを置くクレートです。ハードウェア (port I/O・MMIO)、ロック、プロセス/ページテーブル、グローバルな可変状態に触れない関数だけを移します (`Vec`/`String` を返すのは可)。現在は path 正規化と `Cwd`、VMA テーブル、ユーザ ELF の検証、FAT の BPB 解析と LFN/8.3 名の組み立て、VFS の最長マウント一致、tmpfs の名前検証とページ数/書き込み容量、ネットワークの big-endian/checksum ヘルパー、`sigprocmask` のマスク計算、tty の `Termios` 検証と行編集器が入っています。FAT の mount/I/O とキャッシュ、ARP/IPv4/UDP・ソケット、mmap のページ操作はカーネル側 (`kernel/src/`) に残し、従来どおり QEMU の serial 検査で守ります。

テストは各モジュールの `#[cfg(test)] mod tests` に置きます (`kcore/src/common_tests.rs` は `common` の日時関数用)。`no_std` はテスト時だけ外れ、std が使えます。追加するときは、受理する入力と拒否する入力の両方を `#[test]` にし、エラーを返す API ならエラー文字列も確認してください。

```sh
nix develop -c scripts/unit.sh              # 全部
nix develop -c scripts/unit.sh path::       # モジュール/テスト名で絞る (cargo test のフィルタ)
nix develop -c scripts/unit.sh -- --nocapture
```

`scripts/unit.sh` はホスト triple を `rustc -vV` から取り、`-Zbuild-std=` で build-std を空にして std との衝突を避けます (`RUSTC_BOOTSTRAP=1` はスクリプトが設定)。カーネル側で純粋関数を移したときはテストも一緒に移し、カーネルは `kcore::<module>::...` を import します。同じロジックやテストを `kernel/` に二重に置かないでください。

## 整形・Lint

`rustfmt.toml` は edition だけを指定した最小構成です。整形は `cargo fmt --all`、Lint は `scripts/lint.sh` が `cargo fmt --all --check` と全クレートの clippy (`-D warnings`) を実行します（kernel/user/boot は実ターゲット、common/kcore はホスト、kcore は `--tests` も）。`scripts/test.sh` には入れていません。CI がこれを呼びます。

```sh
nix develop -c scripts/lint.sh
```

Lint 修正は意味を変えない範囲だけです。MMIO/volatile・インライン asm・`repr`/ABI・ループ境界・算術の意味は clippy のために変えません。ハードウェア/ABI 上必要な指摘は `#[allow(clippy::...)]` と一行の理由を付けます。`static mut` の `&raw` アクセスもそのままです。整形のみのコミット `9f71216` は `.git-blame-ignore-revs` に登録しています。

`flake.nix` は `aarch64-darwin` と `x86_64-linux` の devShell を提供します。darwin は edk2/CLANGPDB で X64 OVMF を作り、Linux は nixpkgs の `OVMF.fd` を使います。どちらも `python3` と `gawk` を入れており、OVMF の 4 MiB レイアウトは共通です。

`test.sh` はブート順序 (バナー → `[os] init: starting sh.elf` → sh の挨拶 → `$ ` → `exit` → カーネルの `ready.` → `> `)、組み込みコマンド (help/version/ls/cat/date/uptime/clear)、異常系、全ユーザプログラム、stdin エコー、スケジューラの交互実行、`meminfo` によるフレームリーク確認、VFS のマウント解決 (ホスト unit test)、VFS のマウント表示 (`ls /`・`ls //`)、`/dev`・`/tmp`・`/proc` の疑似ファイルシステム (`vfst`、`ls /`、`cat /proc/uptime`、`/dev/tty` の読み書き、停止ジョブを kill したときの done 表示)、リング3 のクラッシュ復帰、ユーザ空間シェル `sh.elf` (組み込み・外部コマンド・終了コード・Dead スロットの遅延回収)、`dup`/`dup2`/`pipe`/`fcntl` と close-on-exec (`exect cloexec`)、リダイレクション・パイプライン (`wc`/`grep`、4 KiB のパイプを通る `cat kernel.elf | wc` のバイト数一致、`busy | wc` の Ctrl-C)、プロセスグループと tty (`jobt`、SIGTTIN でバックグラウンド読み取りが止まること、Ctrl-Z と `fg`/`bg`/Ctrl-C、停止ジョブを残した `exit`、失敗した `exec` の後の Ctrl-C、`run selfstop.elf` の 137)、ファイル書き込み (`wr`/`cp`/`mkdir`/`rm`/`rmdir`、長いファイル名 (`build.sh` が `long-file-name.txt` を置き、ホスト側で `mtype`/`mdir` と `fsck.fat -n` により LFN エントリを検証)、256 セクタを超える `cp kernel.elf k2.elf`、`close` せず終了しても反映されること) とテスト終了後のホスト側検証 (mtools の `mtype`/`mdir`/`mcopy` で内容を確認し、2 つの FAT コピーの一致と `fsck.fat -n` も確認)、割り込み (ACPI/APIC/IOAPIC の起動ログ、`irqs` のカウンタ (AHCI の MSI 完了割り込みを含む)、`sleep 3000` を挟んだ `uptime` がホストの時計と合うこと)、`fork` と CoW (`forkt`、`run forkt.elf` 前後のフレーム数一致で参照カウントの収支を確認)、無名 mmap (`mmapt` / `mmapt hole` / `mmapt ro` の 142、`run mmapt.elf` 前後のフレーム数一致)、CPU 保護機能 (起動ログの `smep on, smap on, umip on`、`cpuhard` / `cpuhard umip` の終了コード 141)、Ctrl-C (`busy`/`sleep 100000` の終了コード 130、`^C` での行破棄、カーネルシェルの `run busy.elf`) と `kill` (`killt`)、1 MiB を超えるファイル (3 MiB の `BIG.BIN` の `ls` / `cat | wc` / `cp` / `wr -a`、カーネルシェルの `cat` が 1 MiB で切れないこと、`cp` 中のカーネルヒープの増加が 512 KiB 未満であること、ホスト側の `cmp`)、`exec` とカレントディレクトリ (`cd`/`pwd`、相対パス、`/` と `/bin` からのコマンド検索、`exect`、測定セッション末尾の `exec hello` で `sh` が置き換わりカーネルの `> ` に戻ること、ホスト側の `D1/F.TXT`) までを検証します。 ネットワークは `nett` (ソケット)、ホストとの UDP エコー往復 (`host: udp echo ok`)、ゲストからホストへの送信 (`host: udp recv ok`) を検証します (`NET=0` では NIC なしの経路になり、`nett` だけが実行されます)。

P10.0 は boot log の IRQ12 ルート (`[os] ioapic: irq12 -> ... vector 44`) と `[os] input: ps/2 mouse irq12`、kern シャードでの `run fbtest.elf` (warm-up と measured の 2 回、`meminfo` でフレーム回収を検査) と `run inputtest.elf` (QEMU モニタが `mouse_move 20 10` と `mouse_button 1` を注入し、`input: wait` の後に `mouse_move 7 4` を注入してブロック中の `SYS_INPUT` 復帰も確認する) を検査する。フレームバッファはユーザ空間のページテーブルに USER read/write でマップされるため、カーネルコンソールは SMAP 下で RFLAGS.AC を一時的に立てて描画する。

P9 はさらに `vfst` 35–40 と `fdtest` 339–340 で rename/sync を、editor の `TMP`/`BAK` 残骸なしで atomic save を、`date -s` の `time: set` と読み戻しを、host が `HOSTIN.TXT` を書き OS が `HOSTOUT.TXT` を書く交換を検査する。通常終了のホスト `fsck.fat -n` は clean を要求する。`scripts/p9_crash.py` は root の `SAVE.HOLD` で editor の保存マーカーを 1 秒止め、`save: temp-write`/`rename`/`renamed`/`old-or-new` の 4 点で QEMU を SIGKILL する。各ケースは raw image の fsck を残し、再起動して editor の recovery sweep を実行し、対象が旧版か新版であることと回復後の構造 fsck clean を検査する。raw image の `*.TMP`/`*.BAK` と cross-link/lost-chain window は許容する。`save: renamed` は共有チェーンの window を作って recovery が survivor を解放しないことも検査する。ログは `build/p9-crash.log`、各ケースの raw/final image・serial・fsck は `build/p9-crash/` に残る。

## デバッグ（パニック・例外・バックトレース）

カーネルのパニックは `KERNEL PANIC: file:line: message`、リング0例外は `EXCEPTION N (...) err=...` の後に、フレームポインタをたどった `  bt #N 0x...` を出します（最大24フレーム、8バイト境界・単調増加・既知のカーネルスタック内だけを読む）。リング3の `process: fault` では `  ubt #N 0x...` も出ます。ユーザ側の連鎖は `copy_from_user` 経由で読むので、壊れた `rbp` でもカーネルを巻き込みません。この処理は BKL・ヒープ・コンソールロックを取らず、AP上でも panic 中でも動きます。

`scripts/symbolize.sh [log [elf]]` はシリアルログ（省略時は stdin）の `bt`/`ubt` と `rip=` のアドレスに `function+0xoffset` を付けます。フレームの保存 RIP は RETURN アドレス（call の直後）なので、表示は元のアドレスのまま、シンボルと `file:line` は `addr - 1` で引きます。例外の `bt #0`・`ubt #0`・`rip=` はフォールトした命令そのものなので調整しません（パニックの `bt #0` はハンドラの戻りアドレスなので調整します）。ログと一緒に `build/kernel.debug.elf` を渡すと、`addr2line` が使える環境では `file:line` も付きます。`llvm-nm` は rust sysroot の llvm-tools から取ります。

```sh
nix develop -c scripts/symbolize.sh build/shard-kern/serial.log build/kernel.debug.elf
```

`scripts/build.sh` はデバッグ情報付きのカーネルを `build/kernel.debug.elf` に残し、イメージには `--strip-debug` した ELF を入れます（`.symtab` は残るのでシンボル化できます）。

`scripts/debug.sh` は `scripts/run.sh` と同じ SMP/NET/OVMF 設定で QEMU を `-s -S`（gdbstub 1234、停止状態）で起動し、lldb の手順を表示します。別端末（nix develop 内）で:

```sh
lldb build/kernel.debug.elf
(lldb) gdb-remote 127.0.0.1:1234
(lldb) breakpoint set -n kernel_main
(lldb) continue
```

CI (`.github/workflows/ci.yml`) は `ubuntu-latest` で push/PR (main) と手動実行を契機に、`scripts/lint.sh` → `scripts/unit.sh` → 既定の `scripts/test.sh` を TCG で実行し、失敗時は `build/shard-*/{serial,driver,qemu}.log` と `serial.log` を artifact に残します。まだ push していないため、このワークフローは未実行です。

`scripts/test.sh` は `boot` シャードの最後に `crash panic`、`kern` シャードの最後に `crash fault`（どちらもカーネル専用で `help` には出ない）を実行し、パニック/例外・2個以上の `bt`・シンボル化結果（`shell::exec` と `kernel/src/shell.rs` の対応）を検査します。通常のコマンド列の途中で起きたパニック/例外は従来どおり失敗です。

## ブートの流れ

1. OVMF (UEFI ファームウェア) が FAT イメージ内の `EFI/BOOT/BOOTX64.EFI` を起動
2. ブートローダが GOP からフレームバッファ情報を取得
3. ESP から `\kernel.elf` を読み込み、自前の ELF64 パーサで PT_LOAD を解析
4. `AllocatePages` でカーネル本体・フレームビットマップ・ブート情報・ブートスタックを確保
5. 手書きのページテーブル構築ロジックで最終アドレス空間を構築
   - カーネルを高半分 (`0xffffffff80000000`〜) にマップ
   - 全物理メモリを `0xffff800000000000` に 2MiB ページでマップ (physmap)
   - フレームバッファをキャッシュ無効でマップ
6. `ExitBootServices` を呼び、最終メモリマップをブート情報に複製
7. 新しい CR3 / スタックに切り替え、`rdi` = BootInfo へのポインタでカーネルの `_start` へジャンプ

## カーネルの内部 (すべて自前実装)

| 機能 | 実装 |
| --- | --- |
| シリアル出力 | COM1 (0x3F8) を port I/O で直接駆動。`print!` はシリアルとフレームバッファの両方へ出力 |
| GDT / IDT | 手書き。long モード用 16 バイト IDT エントリ、割り込みスタブは `global_asm!`。TSS (RSP0 + 例外用 IST1) を持つ |
| 例外処理 | リング0 の例外はレジスタをログへ出力して halt。リング3 の例外は `process: fault` を出してそのプロセスだけを終了し、シェルは継続する。リング3 の not-present ページフォルトのうちヒープ窓・スタック伸長域・mmap 窓は需要マップで解決する。#DF (ベクタ 8) は専用の IST1 スタックで処理 |
| 割り込み | ACPI の RSDP → XSDT/RSDT → MADT を (チェックサムと physmap 範囲を検証しながら) 読み、ローカル APIC と I/O APIC を MMIO でマップして使う。ローカル APIC タイマはまず PIT チャネル 2 の 59 659 カウント (50 ms = 5 tick) を下限未満のサンプルを捨てながら4窓測定し、その最小値で較正してから 100Hz の周期モード (ベクタ 32) で動かし、キーボード (ISA IRQ1。MADT の上書きがあれば GSI・極性・トリガも反映) と COM1 受信 (ISA IRQ4。同じく GSI・極性・トリガを反映) は I/O APIC 経由でそれぞれベクタ 33・36 に固定配送する。8259 PIC はリマップ (32〜47) した上で全ラインをマスクし、ローカル APIC のスプリアス (0xFF) や PIC のスプリアス IRQ7/15 には EOI を送らない。CPU に APIC がない・RSDP/MADT が使えない場合は PIC + PIT (100Hz) に戻り `[os] irq: pic/pit fallback (理由)` を出す。IDT は 256 エントリ (AHCI MSI 用にベクタ 0x40、AHCI 待機中のウォッチドッグ tick 用に 0x41、SMP の再スケジュール IPI 用に 0x42 を予約) |
| キーボード | IRQ1 PS/2 ドライバと COM1 受信 (IRQ4、ベクタ 36)。スキャンコードセット 1、US レイアウト、Shift・左右 Ctrl 対応 (Ctrl+C は割り込み、他の Ctrl+英字は捨てる)。両経路は同じ SPSC リングバッファに 1 行ずつ入り、`run.sh` のシリアル端末からも操作できる |
| フレームアロケータ | UEFI メモリマップ上のビットマップ方式。conventional メモリと、ExitBootServices 後に不要になる boot-services code/data (型 3/4) を解放対象とする (先頭 1 MiB は常に使用済み扱い)。physmap 経由でビットマップを操作 |
| カーネルヒープ | フリーリスト方式の手書きアロケータで `alloc` クレートを有効化 |
| コンソール | フレームバッファに font8x8 の 8x8 グリフを描画。カーソル・スクロール・色付き。`kcore::vt` の VT100/ANSI 最小部分集合 (CUP/ED/EL/SGR 反転/DECTCEM/CR、分割シーケンス対応) を解釈する |
| AHCI | ICH9 (PCI 00:1f.2) を CF8/CFC で列挙し、BAR5 (ABAR) をページングでマップ。COMRESET・FIS 受信・コマンドエンジン起動までレジスタポーリングで手書き。READ DMA (0xc8) / WRITE DMA (0xca) で 28bit LBA の読み書き、FLUSH CACHE (0xe7) で書き込みを確定。APIC モードで PCI の MSI ケーパビリティ (ステータスのビット 4、ポインタ 0x34 から探索。32/64 ビット両レイアウト対応) があれば MSI (ベクタ 0x40、宛先は BSP の LAPIC) を設定して INTx を止め、コマンドの完了待ちは `sti; hlt` による割り込み駆動になる (`[os] ahci: msi vector 0x40`)。待機中は LAPIC の TPR を 0x30 に上げてタイマ (32) とキーボード (33) を保留し、class 4 の AHCI (0x40)・ウォッチドッグ tick (0x41)・再スケジュール IPI (0x42) は通す。0x40/0x41 は MMIO とアトミックしか触れず、0x42 は BKL 保持中なら EOI だけで戻るので、スケジューラ状態を借用中の syscall 内でも安全。MSI がない・PIC フォールバック・MSI が届かない場合は従来どおりポーリング (`[os] ahci: polling (理由)`) |
| FAT | ahci ドライバの上に実装した FAT16/FAT32 (読み書き)。ベアイメージと MBR パーティション両方に対応。8.3 名と VFAT の長いファイル名 (LFN)、ファイルはヒープに載せずストリーミングで読み書き (サイズの上限は FAT の `u32` のみ)、FAT はヒープにキャッシュ |
| devfs (`/dev`) | 固定の 3 ノード。`null` (読み取り EOF、書き込みは捨ててバイト数を返す)、`zero` (読み取りゼロ埋め)、`tty` (開くたびに新しいコンソールハンドル。呼び出し側が制御端末を持たない場合は open が -1。読み取りは fd 0 と同じ前景グループ/SIGTTIN/ブロック規則、書き込みはコンソール出力で 1 回 1 MiB まで)。`O_CREAT`/`O_TRUNC`/`O_APPEND` は無視して受け付け、`unlink`/`mkdir`/`rmdir` は -1 |
| tmpfs (`/tmp`) | 16 inode (0 はルート)、名前は 1 コンポーネント 63 バイトまでの UTF-8。ファイルデータはフレームアロケータのページのみ (ヒープに載せない) で、1 ファイル 64 ページ (256 KiB)、全体 256 ページ (1 MiB)。`O_TRUNC`・最後のハンドルを閉じた `unlink`・inode 再利用でページを解放し、穴は作れない。`O_TRUNC` 時に他のハンドルが開いていてもページは解放され、その読み取りは EOF、古い位置への書き込みは -1 になる。`getdents`/`stat`/`lseek`/`O_APPEND` は FAT と同じ規則 |
| procfs (`/proc`) | 読み取り専用。`meminfo` (カーネルの `meminfo` と同じ 2 行・同じ項目順、末尾の空行なし)、`uptime` (`up N.CC s`)、`ps` (生存プロセスの pid/ppid/pgid/状態/CPU/名前。名前は保存していないので `?`)、`<pid>` (1 行の状態)。内容は open 時に 1 KiB のハンドル内バッファへ生成し、`read` では作り直さない |
| CPU 保護機能 | CPUID リーフ 7 で SMEP / SMAP / UMIP を検出して CR4 で有効化し、`[os] cpu: smep on, smap on, umip on` を出力 (非対応なら `off`)。カーネルは physmap 経由でのみユーザメモリに触れる。共有フレームバッファの USER マッピングだけは例外で、カーネルコンソールは SMAP 下で RFLAGS.AC を一時的に立てて書き込む。割り込みスタブはリング3 が立てた RFLAGS.AC をカーネル突入のたびにクリアする (SMAP を迂回させない)。UMIP により、リング3 の `sgdt` などは #GP でプロセス終了になる |
| RTC | CMOS (ポート 0x70/0x71) から BCD 変換して日時を取得 |

## シェルのコマンド

| コマンド | 動作 |
| --- | --- |
| `help` | コマンド一覧を表示 |
| `echo <text...>` | 引数をそのまま表示 |
| `clear` | 画面をクリア |
| `date` | CMOS RTC から現在日時を表示 |
| `sleep <ms>` | 指定ミリ秒待機 (最大 10000、タイマ (APIC モードは LAPIC、フォールバックは PIT) の tick を使用) |
| `ls [path]` | ディレクトリ一覧を表示 (VFS 経由)。`/` の FAT に加えて `/dev`・`/tmp`・`/proc` が常にマウントされ、`ls /` では FAT のエントリの後に `dev`/`proc`/`tmp` が `<DIR>` として並ぶ |
| `cat <file>` | ファイル内容を表示 (VFS 経由。4 KiB ずつストリーミングで読むので 1 MiB を超えても切れない)。先頭のチャンクがバイナリなら、実際の長さと先頭 16 バイトの 16 進表示だけを出す |
| `run <file> [<file>...]` | ユーザモード (リング3) で最大 8 個の ELF64 を (SMP 構成ではすべての CPU 上で、ビッグカーネルロック配下の) ラウンドロビンで実行し、全部 (`spawn` された子も含む) 終わるまで待つ (VFS 経由で読み込み。FAT のほか `/tmp` なども可)。1 回のバッチは 1 つの新しいプロセスグループになり前景になりますが、カーネルシェルは停止ジョブを再開できないため Ctrl-Z は無効です (Ctrl-C は従来どおりバッチを 130 で終了)。バッチの全プロセスが停止し、SIGCONT を送れる生存プロセスが 1 つも残らない場合 (例: `run selfstop.elf`) は、誰も再開できないためスケジューラが停止中の全プロセスを SIGKILL し、`exited with status 137` でバッチが終了します (SIGHUP のない documented divergence)。各プロセスは `argc = 1`、`argv[0]` = 渡したパスで始まる |
| `uptime` | 起動からの経過時間を表示 (タイマ tick) |
| `meminfo` | フレームの空き/使用数とヒープの使用量を表示 |
| `irqs` | 割り込み元ごとのカウンタを表示 (`irqs: timer N, keyboard N, serial N, ahci N, spurious N, unknown N`) |
| `version` | バージョン文字列を表示 |
| `reboot` | 8042 キーボードコントローラ経由で再起動 |

行編集は Backspace に対応しています。Ctrl-C は入力途中の行を捨てて `^C` を表示し、新しいプロンプトを出します (`run` で起動したフォアグラウンドのプロセスがあれば、そのグループに SIGINT を送って終了コード 130 で終了させる: `run: 'busy.elf' exited with status 130`)。`run` のバッチは Ctrl-Z の対象外です (停止したバッチをカーネルシェルから再開できないため)。

## ユーザモード (リング3) とシステムコール

GDT にユーザコード (0x18) / ユーザデータ (0x20) デスクリプタ (DPL3, L=1) と 104 バイト TSS (RSP0 = プロセス用カーネルスタック) を追加し、IDT にベクタ 0x80 の DPL3 ゲートを追加した。ユーザプログラムは `int 0x80` でシステムコールを呼ぶ。ABI v2 は `rax` = 番号、`rdi`/`rsi`/`rdx` = 第1/2/3引数、戻り値 = `rax`。エラーは `u64::MAX` (-1)、`read` の EOF は 0。番号とフラグは `common/src/lib.rs` でカーネルとユーザが共有する (番号は 0〜51、16 は予約で未知の番号は -1。52〜56 の定数は予約済みで未実装)。シグナルは `SIG_HUP` 1・`SIGINT` 2・`SIGKILL` 9・`SIGUSR1` 10・`SIGTERM` 15・`SIGCHLD` 17・`SIGCONT` 18・`SIGSTOP` 19・`SIGTSTP` 20・`SIGTTIN` 21・`SIGTTOU` 22 を使い、`NSIG` = 24 (0/3–8/11–14/16 は未使用)。

| システムコール | 引数 | 動作 |
| --- | --- | --- |
| `exit` (0) | rdi = 終了コード | 終了コード (rdi) を PCB に記録して次の実行可能プロセスへ切り替え。親が生きていればスロットは Zombie (`wait` で回収されるまでユーザ空間・カーネルスタックと終了コードを保持。fd は終了の時点で閉じる)、そうでなければ Dead。最後のプロセスならシェルへ戻る。0 以外のコードは `run` が `run: '<名前>' exited with status N` と表示する。リング3 のフォルトで kill された場合は `128 + 例外ベクタ` (ページフォルトは 142) |
| `write` (1) | rdi = fd, rsi = バッファ, rdx = 長さ | fd 1/2、書き込み用に開いた VFS のファイル fd (FAT/tmpfs)、書き込み用 `/dev/tty`。ユーザ範囲を全ページ検証してから physmap 経由でコピーし、stdout/stderr ならシリアル + コンソールへ出力 (非 UTF-8 はシリアルのみ)、ファイル fd ならバックエンドの現在位置へ書く (FAT はデータをその場でディスクへ書き、サイズ・先頭クラスタのメタデータは最後の参照が閉じるときに反映。tmpfs はフレームへ書き、上限に達したら書けた分を返す)。返り値 = 書き込めたバイト数。stdout/stderr への 1 回の呼び出しは 1 MiB まで (IF=0 で動くため)。ファイル fd には 1 回あたりの上限がなく (4 KiB ずつコピーして書き、上限はボリュームと FAT の 4 GiB だけ)、途中で FAT のエラーが起きたときは、それまでに書けたバイト数を返す (位置も進んでいる。何も書けなかったときだけ -1)、読み取り専用の fd は -1。パイプの書き込み端は 1 回の呼び出しで最大 4096 バイトまでを書き、入った分だけを返す (部分書き込み。ulib の `write_all` が繰り返す)。空きがなくリーダが残っていればブロックして再実行し、リーダがいなければ -1 |
| `read` (2) | rdi = fd, rsi = バッファ, rdx = 長さ | fd 0 と読み取り用に開いた `/dev/tty` は完結した行 (改行、`len` バイト以上、またはリング満杯) が溜まるまで呼び出しプロセスだけをブロックし (他のプロセスは動き続ける)、起床後に syscall を再実行する。それまでキー入力は 1 バイトも消費しない。改行またはバッファ満杯で部分返却。ファイル fd は VFS 経由で現在位置から読み、EOF で 0 (procfs は open 時のスナップショット)。1 回の上限は 4096 バイト。既定は cooked (`ICANON`) で、`ICANON=0` の raw では `VMIN`/`VTIME` に従う: `(VMIN>0, VTIME=0)` は `min(VMIN, len)` バイトまで待つ (`Wait::Stdin`)、`(VMIN=0, VTIME>0)` は最初の 1 バイトか `VTIME × 100 ms` の期限まで待ち、期限なら 0 (`Wait::TtyTimeout`)、`(0,0)` は入力が無ければ即 0。`VMIN`/`VTIME` は raw 専用で、両方非 0 は `TCSETS` が拒否する。`ISIG=0` なら 0x03 もデータ (raw の終端にはならない)。パイプの読み出し端は溜まっているバイトを返し、空でライタが残っていればブロックして再実行 (何も消費しない)、空でライタがいなければ 0 (EOF) |
| `open` (3) | rdi = NUL 終端パス, rsi = flags | `O_RDONLY` (1) 単独: VFS のファイル (FAT/tmpfs/procfs/devfs) をストリーミングで読む fd (3 以上) を返す (ファイル全体をメモリに読み込まず、サイズの上限もない)。ディレクトリのパス (マウントポイントを含む) は `getdents` 用のディレクトリ fd (`.`/`..` を除いたスナップショット) になる (`read`/`lseek` は -1)。マウントは `/` の FAT と `/dev`・`/tmp`・`/proc`。`/dev` のデバイスは `O_CREAT`/`O_TRUNC`/`O_APPEND` を無視して受け付け、procfs を書き込み用に開くのは -1。`O_WRONLY` (2) に `O_CREAT` (4: 無ければ作成。8.3 名または長い名前)・`O_TRUNC` (8: 空から始める)・`O_APPEND` (16: 常に末尾へ書く) を組み合わせて書き込み用に開く。`O_TRUNC` なしなら既存の内容を先頭からその場で上書きする (`O_TRUNC` ではディスク上の古いデータがコミットまで残る)。`O_RDWR` はなく、fd は読み取り専用か書き込み専用のどちらか。`O_CLOEXEC` (1<<19) はどちらにも併用でき、新しい fd に `FD_CLOEXEC` を立てる (`exec` の成功時に閉じる)。`O_RDONLY`/`O_WRONLY` のどちらか一方だけが必須で、それ以外の組み合わせは -1 |
| `close` (4) | rdi = fd | 記述子を破棄する。最後の参照が閉じるときに、書き込み用 fd のメタデータをバックエンドへ反映する (FAT はサイズ・先頭クラスタをディレクトリエントリと FAT へ。失敗は -1)。プロセスの終了・kill・フォルト時にも、終了の時点 (回収より前) で同じ処理を行う。同じファイルを複数の fd で開いたとき、読み手は書き手がそれまでに書いたバイトを (書き手が閉じる前から、現在のサイズまで) 読めるが、`stat`/`ls` のサイズは最後のコミット時点のもの。開いたまま `unlink` されたファイルは名前だけがすぐ消え、読み書きは最後の `close` まで続けられ、クラスタはそのとき解放される。0/1/2 も閉じられるが、以降の操作は失敗する |
| `lseek` (5) | rdi = fd, rsi = offset, rdx = whence | 通常ファイル (VFS の FAT/tmpfs/procfs ハンドル; 現在のライブサイズまで)。`SEEK_SET`/`SEEK_CUR`/`SEEK_END` (0/1/2)。範囲外は -1。デバイスは対象外 |
| `brk` (6) | rdi = 要求アドレス (0 で現在値) | ページ単位に切り上げてヒープブレークを移動し、新しいブレークを返す。固定ウィンドウ `0x2000_0000`–`0x2400_0000` (64 MiB) の外やオーバーフローは -1。brk 自体はページをマップしない |
| `sleep` (7) | rdi = ミリ秒 | 10 ms の tick 単位に切り上げた時間だけ呼び出しプロセスをブロックし、0 を返す (0 ms は即時リターン)。他のプロセスは実行され、実行可能なものが無ければカーネルは `sti; hlt` でアイドルする |
| `getpid` (8) | なし | 呼び出しプロセスの pid (1 から単調増加、起動中は再利用されない) |
| `spawn` (9) | rdi = NUL 終端パス, rsi = 引数文字列ポインタの配列, rdx = argc, r10 = 子のプロセスグループ | 子プロセスを生成して pid を返す (失敗は -1 でスロットを消費しない)。argc ≤ 16、各引数は NUL 込み 256 バイト以下、合計 4096 バイト以下。`r10`: 0 = 呼び出し側のグループを継承、`SPAWN_PGID_NEW` (`u64::MAX`) = 新しいグループ (pgid = 子の pid)、`SPAWN_PGID_NEW_FG` (`u64::MAX - 1`) = 新しいグループを作り実行前にコンソールの前景にする、それ以外 = 既存の pgid に参加 (存在しなければ -1)。センチネルは pid より十分大きいので実在の pgid と衝突しない。FG を要求したのが前景グループでなく SIGTTOU を無視/ブロックしていなければ、何も作らず SIGTTOU を送って再実行する。子は実行可能状態で `_start(argc, argv)` (rdi/rsi) から空のシグナルマスクで始まり、呼び出し側はそのまま走り続ける |
| `wait` (10) | rdi = 子の pid (0 で任意の子), rsi = ステータスの書き込み先 (0 可), rdx = フラグ | Zombie の子を回収して (ユーザ空間・カーネルスタックを解放。fd は子の終了時に閉じ済み) その pid を返し、終了コードを書き込む。子がいるがまだ終了していなければ呼び出しプロセスだけをブロックして syscall を再実行する。該当する子がない・ステータスポインタが不正なら -1。`WNOHANG` (1) は誰も終了していないときブロックせず 0 を返す。`WUNTRACED` (2) は停止した子を 1 回だけ報告し (status = `STOP_TAG \| シグナル`、`STOP_TAG` = 1<<63)、`WCONTINUED` (4) は再開した子を 1 回だけ報告する (`CONT_TAG` = 1<<62)。タグ付きの値は終了コードとしては返らない。それ以外のビットは -1 |
| `getdents` (11) | rdi = ディレクトリ fd, rsi = バッファ, rdx = バイト長 | `DirEnt` レコードを入るだけ書き込み、書いたバイト数 (`DirEnt` サイズの倍数) を返す。ディレクトリ末尾で 0。ディレクトリでない fd・不正なバッファ・1 件分に満たない長さは -1。書き込みが成功してから初めてエントリを消費する |
| `stat` (12) | rdi = NUL 終端パス, rsi = `Stat` の書き込み先 | `Stat` を書いて 0、存在しない・ポインタ不正は -1。出力ポインタは VFS に触れる前に検証する。ルート (`/`、空文字列) とマウントポイントはディレクトリで、サイズはバックエンドのエントリ上の値 (オープン中のライブサイズではない) |
| `yield` (13) | なし | 次の実行可能プロセスへ syscall の出口で CPU を譲る (タイマと同じラウンドロビン)。0 を返す。他に実行可能なプロセスが無ければすぐ戻る |
| `uptime` (14) | なし | 起動からのミリ秒 (tick × 1000 / HZ、10 ms 粒度) |
| `time` (15) | なし | Unix エポック秒。CMOS RTC は UTC (QEMU の既定) とみなし、カーネルが `days_from_civil` で変換する。ulib の `civil_from_epoch` が逆変換 (どちらも `common` の `const fn` で、往復の整合性は `const` アサートで確認) |
| 16 (予約) | — | 使わない。旧 `setfg` の番号で、40〜46 を追加しても 17 以降をずらさないため欠番のまま残す (未知のシステムコールは -1) |
| `kill` (17) | rdi = pid (負なら -pgid), rsi = シグナル番号 | 対象プロセス (負の pid ならそのグループの生きている全メンバー) にシグナルを送る。9 = SIGKILL (終了コード 137)、1 SIG_HUP (129) / 2 SIGINT / 10 SIGUSR1 / 15 SIGTERM / 17 SIGCHLD / 18 SIGCONT / 19 SIGSTOP / 20 SIGTSTP / 21 SIGTTIN / 22 SIGTTOU。SIGKILL と SIGSTOP は捕捉もブロックもできない。既定動作: SIGCONT は Stopped のプロセスを再開し (実行中のプロセスへの既定 SIGCONT は捨てる。ハンドラがあれば通常配送)、SIGSTOP/SIGTSTP/SIGTTIN/SIGTTOU は停止、それ以外は 128 + 番号で終了。0 = 存在確認 (何も送らず、pid/グループが生きていれば 0、そうでなければ -1)。未知の pid/グループ・未対応のシグナルは -1。権限モデルはなく、どのプロセスも生きている任意の pid/グループに送れる (シングルユーザの趣味 OS。`kill.elf` が sh のバックグラウンドジョブに届く必要がある)。ブロック中のシグナルは保留のままで待ちを起こさない。配送は割り込みハンドラの出口 (安全点) で行う |
| `unlink` (18) | rdi = NUL 終端パス | ファイルを削除 (バックエンドがクラスタチェーンを解放し、エントリを 0xE5 にする)。ディレクトリ・マウントポイント・存在しないパス・ポインタ不正は -1。成功で 0 |
| `mkdir` (19) | rdi = NUL 終端パス | ディレクトリを作る (`.` と `..` を持つ 1 クラスタ)。8.3 名または長い名前 (LFN)。親が無い・既に存在する・ディスク/ルート満杯は -1。成功で 0 |
| `rmdir` (20) | rdi = NUL 終端パス | 空のディレクトリを削除。空でない・ディレクトリでない・ルート・ポインタ不正は -1。成功で 0。他プロセスの cwd でも削除でき、cwd 文字列は残る (FAT/tmpfs とも同じ) |
| `dup` (21) | rdi = fd | 同じオープンファイル (位置・パイプの端を共有) を指す、最も小さい空き fd (0 も含む) を返す。新しい fd の `FD_CLOEXEC` はクリアされる。不正な fd は -1 |
| `dup2` (22) | rdi = 元の fd, rsi = 新しい fd | 新しい fd を先に閉じてから元と同じオープンファイルを指させ、新しい fd を返す (書き込み用ファイルならこの時点で最後の参照なら書き出す)。`old == new` は何もせず新しい fd を返す (フラグもそのまま)。新しい fd の `FD_CLOEXEC` はクリアされる。不正な fd・範囲外は -1 |
| `pipe` (23) | rdi = `[u64; 2]` へのユーザポインタ, rsi = flags | 4 KiB のリングを持つパイプを作り、読み出し fd と書き込み fd を書き込んで 0 を返す (ポインタと flags は何かを作る前に検証。flags は 0 か `O_CLOEXEC` で、後者なら両端に `FD_CLOEXEC` を立てる。空き fd が 2 つ必要)。ライタが残っている間、空のパイプの `read` はブロックし、ライタが全員閉じると 0 (EOF)。`write` は入る分だけ書き、満杯ならブロックし、リーダが全員閉じていれば -1。`lseek` は -1 |
| `mmap` (24) | rdi = ヒント, rsi = 長さ, rdx = prot | 無名のゼロ初期化メモリを mmap 窓 (`0x10_0000_0000`〜`0x20_0000_0000`) に確保し、ページ境界のアドレスを返す。prot は `PROT_READ` (1) 単独か `PROT_READ \| PROT_WRITE` のみ (`PROT_EXEC` は W^X のため、`PROT_NONE` は未対応で -1)。長さはページ単位に切り上げ (0 は -1、プロセスあたり合計 256 MiB まで)。ヒント 0 は最初に収まる位置、0 以外はページ境界・窓内・空きのときだけ採用 (`MAP_FIXED` の置換なし)。確保時にフレームは消費せず、最初の触れたページでフォルトして割り当てる。領域はプロセスごとの VMA 表 (16 エントリ、隣接する同じ prot は結合) で管理 |
| `munmap` (25) | rdi = アドレス, rsi = 長さ | ページ境界のアドレスと 0 より大きい長さ (ページ単位に切り上げ) で、窓内の範囲を解放する (未マップの穴は 0 のまま許容)。VMA の分割に空きエントリが要る場合は何も変えずに -1 |
| `mprotect` (26) | rdi = アドレス, rsi = 長さ, rdx = prot | ページ境界のアドレスと 0 より大きい長さで、範囲が VMA で完全に覆われているときだけ保護を変更 (存在するページは W ビットも更新)。そうでなければ -1 |
| `fork` (27) | なし | 呼び出しプロセスを複製する。親には子の pid、子には 0 を返し、スロット不足・フレーム不足なら -1 (途中まで作った状態は完全に巻き戻す)。アドレス空間は書き込み時コピー (CoW): 書き込み可能だったページは親子とも書き込み不可にして CoW ビット (PTE のビット 9) を立て、フレームは共有する (読み取り専用ページは CoW ビットなしで共有、フレームバッファはそのまま)。最初の書き込みでページフォルトが起き、他に共有者がいなければ書き込み可に戻し、いれば 4 KiB をコピーして自分専用にする。カーネルが `read`/`pipe`/`stat`/`wait` などでユーザメモリへ書く場合も、先に CoW を解消してから書く。fd は `spawn` (0/1/2 のみ) と違い **16 本すべて** を同じ番号・同じオープンファイルとして子と共有する。VMA 表 (mmap)・ヒープ・スタックの管理情報もそのまま複製される |
| `exec` (28) | rdi = NUL 終端パス, rsi = 引数文字列ポインタの配列, rdx = argc | 呼び出しプロセスのイメージを置き換える (POSIX の `execve` 風)。パス・引数の取り込みと制限は `spawn` と同じ。ELF の検証と**新しい完全なユーザアドレス空間** (新しい PML4・セグメント・argv 付きスタック・フレームバッファ) の構築を、古いものに触れる前に済ませるので、失敗 (不正ポインタ・ファイルなし・不正な ELF・フレーム不足) は -1 で、呼び出し側は何も変わらずに続行する。成功すると CR3 を新しい PML4 に切り替え、古い空間を参照カウント付きの `destroy` で解放し (CoW 共有フレームは所有者を減らすだけ)、VMA・ヒープ・スタック下限を初期化し、システムコールのフレームを書き換えて新しいエントリへ `rdi = argc, rsi = argv`・RFLAGS `0x202`・他のレジスタは 0 で再開する (戻らない)。pid・親・プロセスグループ・カレントディレクトリ・保留中の kill と、`FD_CLOEXEC` の立っていない fd は引き継がれる。`FD_CLOEXEC` の fd は新しいイメージの確定後に閉じる (`process::close_on_exec`。最後の参照ならファイルのコミットやパイプ相手の起床を伴う)。失敗した `exec` は fd を 1 本も触らない |
| `chdir` (29) | rdi = NUL 終端パス | カレントディレクトリを変える。パスはカレントディレクトリからの相対も可 (下記「パスの解決」)。存在しない・ディレクトリでない (マウントポイントはディレクトリなので可) なら -1。保存するのは正規化した絶対パス (入力どおりの大文字小文字) |
| `getcwd` (30) | rdi = バッファ, rsi = 長さ | NUL 終端の絶対パスを書き込み、NUL を除いた長さを返す。バッファが小さい・書き込み不可 (読み取り専用ページを含む) なら -1 で何も書かない |
| `sigaction` (31) | rdi = シグナル番号, rsi = ハンドラ, rdx = リストアラ | ハンドラ (0 = 既定動作, 1 = 無視, またはユーザ空間アドレス) とリストアラ (ハンドラの戻り先。通常は ulib の `int 0x80` で `sigreturn` を呼ぶトランポリン) を登録する。対応シグナルは `SIG_HUP` を含む。SIGKILL・SIGSTOP・未対応のシグナル・ユーザ空間でないハンドラ/リストアラのアドレスは -1 (SIGSTOP は捕捉も無視もできない)。ハンドラはシグナルのリング3 復帰時に `rdi` = シグナル番号で呼ばれ、実行中は同じシグナルがブロックマスクに追加される (`sigreturn` がフレームの `old_mask` に戻す。`sigprocmask` で操作できる) |
| `sigreturn` (32) | なし | ハンドラから戻ったとき、ユーザスタック上のシグナルフレーム (保存レジスタ・rip・cs・rflags・rsp・ss・シグナル番号・ブロックマスク) を読み戻して中断した処理を再開する。ブロックマスクは `old_mask` に戻し、未対応のビットと SIGKILL/SIGSTOP は落とす (偽造した `old_mask` は `sigprocmask` と同じ意味しか持たない)。cs/ss がユーザセレクタでない・rip/rsp が `USER_TOP` 以上・不正なフレームは、呼び出しプロセスを終了コード 139 で終了させる (カーネルはフォルトしない)。rflags は CF/PF/AF/ZF/SF/DF/OF/AC だけを残し、IF を立て、TF/RF などは落とす (デバッガ非対応なのでトラップフラグはシグナルをまたいで残さない) |
| `getcpu` (33) | rdi = 0 / 1 | 0: 呼び出し時点で実行中の CPU の番号 (0 = ブート CPU。スケジューラがプロセスを CPU 間で移すので、次の命令では変わりうる)。1: オンラインの CPU 数。それ以外は -1 |
| `socket` (34) | rdi = 種類 (`SOCK_DGRAM` = 2、任意で `O_CLOEXEC` を OR) | UDP ソケットを作り、fd (3 以上) を返す (`O_CLOEXEC` 付きなら `FD_CLOEXEC` を立てる)。`read`/`write`/`lseek` は -1、`close`/`dup`/`dup2`/`fork` は通常の fd と同じ (ソケットを共有)。種類違い・空き fd なし・ソケット 8 個使用済みは -1 |
| `bind` (35) | rdi = fd, rsi = ポート (1〜65535) | ソケットにポートを割り当てて 0。不正な fd / ソケット以外の fd、ポート 0、バインド済み、他のソケットが使用中のポートは -1 |
| `sendto` (36) | rdi = fd, rsi = バッファ, rdx = 長さ (最大 1472), r10 = `SockAddr` へのポインタ | 宛先 (`ip`/`port`) に 1 データグラムを送り、長さを返す。未バインドのソケットは先にエフェメラルポート (49152〜) を割り当てる。宛先が 10.0.2.15 / 127.x のときは NIC を使わずローカルに配送する。ポインタ不正・長すぎ・経路なし (NIC なしでの外部宛て)・255.255.255.255 や 10.0.2.0/10.0.2.255 宛て・ARP 待ちの枠が埋まっているときは -1。UDP なので受信側が居なくても成功する |
| `recvfrom` (37) | rdi = fd, rsi = バッファ, rdx = 長さ, r10 = `SockAddr` へのポインタ (0 可) | 最も古いデータグラムを取り出して、コピーしたバイト数を返す (長さを超える分は切り捨て)。`r10` があれば呼び出し側が `flags` (`MSG_DONTWAIT` = 1) を渡し、戻りで `ip`/`port` に送信元が入る。何も無ければブロックする (パイプの `read` と同じ再実行方式: シグナルハンドラは走って呼び出しは再開、SIGINT の既定動作で終了)。`MSG_DONTWAIT` なら -1 (フラグは `SockAddr` の中にあるので、`r10` = 0 の呼び出しは常にブロックする。ポーリングするには `MSG_DONTWAIT` 付きのアドレスブロックを渡す) |
| `fcntl` (38) | rdi = fd, rsi = コマンド, rdx = フラグ | ディスクリプタフラグ。`F_GETFD` (1) は `FD_CLOEXEC` (1) か 0 を返す。`F_SETFD` (2) は rdx (0 か `FD_CLOEXEC`) を設定して 0。フラグは**ディスクリプタ (スロット) ごと**で、共有オープンファイルには付かない。`dup`/`dup2` は新しい fd でクリアし、`fork` はコピーし、`exec` は成功時に立てた fd を閉じる。未知のコマンド・フラグ、範囲外/未オープンの fd は -1 |
| `sigprocmask` (39) | rdi = how (`SIG_BLOCK` 0 / `SIG_UNBLOCK` 1 / `SIG_SETMASK` 2), rsi = セット (値渡し、ビット n = シグナル n) | ブロックマスク (シグナルマスク) を変更して**変更前**のマスクを返す。ブロック中のシグナルは保留のまま、ブロック中の待ちを起こさない。保留中のシグナルを解除すると、このシステムコールの出口 (ユーザへ戻る前) に配送される。未対応のシグナルのビットは -1 (タイポを黙って無視しない)、SIGKILL と SIGSTOP のビットは黙って落とす (どちらもブロックできない)。ポインタ引数はない |
| `setpgid` (40) | rdi = pid (0 = 自分), rsi = pgid (0 = 対象の pid) | プロセスをプロセスグループへ移す。対象は呼び出し側かその子で、Zombie/Dead は不可。対象がセッションリーダ (`sid == pid`) の場合と、対象の `sid` が呼び出し側と違う場合 (子が `setsid` した後) は -1。対象の pid 自身以外のグループは、生きているメンバーか Zombie メンバー (パイプラインの先頭が先に終了した場合) が必要。Dead/回収済みだけのグループは不可。成功で 0、失敗で -1 |
| `getpgid` (41) | rdi = pid (0 = 自分) | そのプロセスのプロセスグループ。未知の pid は -1 |
| `tcsetpgrp` (42) | rdi = fd, rsi = pgid | rdi は 0 かつコンソールの標準入力 (`Stdin`) オブジェクトのときだけ有効。`/dev/tty` の fd (0 に `dup2` した場合も) はオブジェクトが違うため -1。pgid = 0 は -1 (前景なしにするとシェルが次の read で入力を失う)。pgid のグループには生きているメンバーが必要 (Zombie だけのグループは不可; 停止中は可)。コンソールの前景グループにして、そのグループの `Wait::Stdin`/`Wait::TtyTimeout` の待ち手を起こす (入力が既に溜まっていても読めるように)。前景グループにいない呼び出し側は SIGTTOU を自分のグループに送って再実行する (SIGTTOU をブロック/無視していればそのまま成功)。前景グループのメンバー・前景なし・前景グループに生きているメンバーがいない場合は常に成功。成功で 0 |
| `tcgetpgrp` (43) | rdi = fd | fd 0 かつ `Stdin` オブジェクトならコンソールの前景プロセスグループ (0 = なし)、それ以外 (`/dev/tty` を含む) は -1 |
| `setsid` (44) | なし | 新しいセッションを作る。呼び出し側がそのセッションリーダかつプロセスグループリーダになり (`sid = pgid = pid`)、`ctty` フラグを落とす (`ctty = false`; `/dev/tty` は開けなくなり、`TIOCSCTTY` で付け直せる)。既にプロセスグループリーダ (`pgid == pid`) なら -1、成功で 0。boot session は `sid = 0` で、カーネルの `run`/init から `fork`/`spawn` したプロセスは `sid = 0`・制御端末ありを継承し、`exec` は両方保持する |
| `getsid` (45) | rdi = pid (0 = 自分) | そのプロセスのセッション ID。生きているプロセスと Zombie が対象で、未知/Free の pid は -1。boot session のプロセスは 0 を返す |
| `ioctl` (46) | rdi = fd, rsi = request, rdx = ユーザポインタ | コンソール tty の属性・前景グループ・テキストサイズ。読み取り可能なコンソール (fd 0 の `Stdin` または読み取り用 `/dev/tty`) だけが対象 (42/43 の `tcsetpgrp`/`tcgetpgrp` は従来どおり fd 0 `Stdin` のみ; これは ioctl 側だけの文書化された拡張)。`TCGETS` (0x5401) / `TCSETS` (0x5402) は 24 バイトの `Termios` をコピーし (既定は cooked)、`TCSETS` は全体を検証してから反映する (未知の iflag/oflag/cflag/lflag、予約 cc、canonical での非 0 VMIN/VTIME、両方非 0 の VMIN/VTIME は -1 で何も変えない)。`TIOCGWINSZ` (0x5413) は 8 バイトの `Winsize` (rows/cols/xpixel/ypixel; 1280x800 の 8x8 グリッドで 160x100、xpixel/ypixel は 0) をコピーする。`TIOCGPGRP` (0x540F) / `TIOCSPGRP` (0x5410) は `u64` の pgid をコピーし、`TIOCSPGRP` は pgid 0・生きているメンバーのいないグループを拒否し、`tcsetpgrp` と同じ SIGTTOU/再実行規則に従う。`TIOCSCTTY` (0x540E) はセッションリーダで制御端末を持たず、所有者が 0 か自分のセッションのときだけ成功し、`ctty` と `owner_sid` を設定する。`TIOCNOTTY` (0x5422) は `ctty` を落とし、呼び出し側がセッションリーダならコンソール前景グループへ SIGHUP を送って所有者を解除する。不正な fd/要求/ポインタは -1 |
| `rename` (47) | rdi = src, rsi = dst, rdx = flags | FAT/tmpfs のファイル rename。FAT は同一ディレクトリのファイルのみ (dir・cross-directory・mount 越えは -1)、flags 0 は宛先既存を拒否し、`RENAME_REPLACE` (1) は既存ファイルを置換する。FAT は同一セクタなら 1 回の RMW、またぐ場合は新しいエントリを先に書き FLUSH してから旧エントリを削除する (クラスタは失敗時に解放しない。共有チェーン window は editor の recovery sweep が解消する)。open 中の FAT node は new entry の位置へ追随し、replace は open 中なら拒否する。`a`/`A` は FAT の case alias として no-op。tmpfs は in-memory の rename。ジャーナルはない | 0 / -1 |
| `sync` (48) | なし | 開いている dirty な FAT node を commit し、FAT の全コピー/FSInfo と AHCI FLUSH CACHE を実行する。最初の失敗で -1 (node は dirty のまま再試行可能) | 0 / -1 |
| `settime` (49) | rdi = Unix 秒 | CMOS RTC を UTC で設定する (BCD/12h/24h は現在のモードを保存し、SET bit で更新を止めて書き込む)。2000–2099 のみ、任意プロセスが呼べる (capability なし・シングルユーザ OS)、失敗は -1 | 0 / -1 |
| `fb_info` (50) | rdi = `FbInfo` の書き込み先 (48 バイト) | 起動時のフレームバッファ情報 (`addr`, `size`, `stride_px`, `width`, `height`, `rshift`, `gshift`, `bshift`, `bpp`=32) をコピーして 0。書き込み不可・不正ポインタは -1。フレームバッファは全ユーザ空間に 1:1 の USER read/write (`PCD`, `DEV_NOFREE`) でマップされている | 0 / -1 |
| `input` (51) | rdi = `InputEvent` 配列, rsi = 最大イベント数, rdx = flags | キーボード (変換済み文字) と PS/2 マウスのイベントを最大 64 件 (各 16 バイト) コピーして件数を返す。イベントが無ければ flags 0 でブロック (起床後再実行)、`INPUT_NONBLOCK` (1) で 0。未知の flags・書き込み不可ポインタは -1。マウスの dy は下向き正 | イベント数 / 0 / -1 |
`DirEnt` (`common`、`#[repr(C)]`、264 バイト、パディングなし、サイズは `const` アサートで固定): `size: u32` (オフセット 0、ディレクトリは 0)、`kind: u8` (4、`KIND_FILE` = 1 / `KIND_DIR` = 2)、`name_len: u8` (5、最大 255)、`name: [u8; 256]` (6、UTF-8、NUL 埋め。有効な長いファイル名があればそれ、なければ大文字の 8.3 `NAME.EXT`)、`_reserved: [u8; 2]` (262、常に 0)。`Stat` は `size: u64` と `kind: u64` の 16 バイト。ulib には `getdents(fd, &mut [DirEnt])` (エントリ数を返す) と `stat(path, &mut Stat)` がある。

プロセススロットごとに最大 64 個の fd (0..63、`FD_CLOEXEC` は 64-bit ビットセット) を持ち、実装は `kernel/src/fd.rs`。通常ファイルの fd は VFS の `VfsFile` (ファイルシステムタグ・バックエンドハンドル・位置/読み書き方向/append) を保持し、`fd.rs` は特定のファイルシステムを直接知りません。端末属性は 24 バイトの `Termios` (`ISIG`/`ICANON`/`ECHO`/`ECHOE` と `VERASE`/`VKILL`/`VEOF`/`VMIN`/`VTIME`; `iflag`/`oflag`/`cflag`・予約 cc は 0 必須) で、既定は `ISIG|ICANON|ECHO|ECHOE`・`VERASE=0x08`/`VKILL=0x15`/`VEOF=0x04` の cooked 経路です。`Termios::raw()` は旧来の `ISIG` のみのブロックを返します。`VMIN`/`VTIME` は raw モードでのみ有効 (`(VMIN>0,VTIME=0)` = 最小バイト待ち、`(0,VTIME>0)` = 1 バイトか `VTIME×100ms`、`(0,0)` = 非ブロック) で、canonical での非 0 と `(>0,>0)` は `TCSETS` が拒否します。`OPOST`/`ONLCR` (出力の改行変換) は未実装です。コンソールは 1 つだけで、SIGHUP はセッションリーダの終了と `TIOCNOTTY` のときだけ発生します (キャリア検出はありません)。`ISIG=0` では Ctrl-C/Ctrl-Z はシグナルではなく `0x03`/`0x1a` のデータになり、シグナルに使われた Ctrl-C/Ctrl-Z は行編集器の途中の行も捨てます。`ICANON=0` で `ECHO=1` のときは fd 層が読んだバイトをエコーし、ESC は PS/2/COM1 のどちらからも tty のデータとして渡ります。`ICANON` を有効にすると fd 0 と読み取り用 `/dev/tty` が 1024 バイトのカーネル行編集器を共有し、行編集・`ECHO`/`ECHOE` のライブエコー・VEOF が動きます。fd 0 と読み取り用 `/dev/tty` は同じ前景ゲートと `Wait::Stdin` を通り、書き込み用 `/dev/tty` は stdout/stderr と同じコンソール出力 (1 回 1 MiB まで) です。各スロットは共有オープンファイルへの参照のほかに `FD_CLOEXEC` を 1 ビット持つ (POSIX どおりディスクリプタ単位で、共有オープンファイルには付かない): `open`/`pipe`/`socket` が作成時に立てられ、`fcntl` で読み書きし、`dup`/`dup2` は新しい fd でクリアし、`fork` はコピーする。`exec` の成功時は新しいイメージの確定後に `FD_CLOEXEC` の fd を閉じ (失敗時は何も閉じない)、`spawn` は 0/1/2 のうち `FD_CLOEXEC` のものを子に渡さない (子では空になる)。プロセス作成時に 0/1/2 をインストールし、プロセスの終了・kill・フォルトの時点 (`wait` による回収より前) に fd テーブルを破棄して、ファイルをコミット・クローズする。パイプの書き込み端も終了時に閉じるので、親は `wait` の前にパイプを EOF まで読める (`pipet.elf` が確認)。書き込み用 fd のコミットは AHCI を割り込み禁止で駆動する。PIC フォールバックではポーリングなのでその間 PIT の tick が失われうるが (大きなファイルでは uptime が遅れるだけ)、APIC モードでは 0x41 のウォッチドッグ tick で LAPIC タイマが進み続ける。fd 0 の `read` は行が揃うまで呼び出しプロセスだけをブロックする (他のプロセスは動き続け、全員がブロックなら `sti`/`hlt` でアイドルする) ため、`run echo.elf` は改行が入力されるまでシェルに戻らない点に注意。ユーザ側のラッパーは `user/src/lib.rs` (`ulib`) にまとめ、`crash` 以外のすべてのユーザプログラムが共有する。

`brk` のヒープは ELF (0x400000) とユーザスタック (上位 0x7ffff000) から十分離れた `0x2000_0000` から最大 64 MiB。ブレークを広げてもフレームは消費せず、初回アクセスのページフォルトでゼロ埋めページを `PRESENT|WRITABLE|USER|NX` としてマップする。ユーザスタックも初期 8 ページ (0x7fff7000 まで) から下方へ最大 64 ページ (256 KiB、床は 0x7ffb7000) まで需要マップで伸びる。保護違反、スーパーバイザアクセス、アドレス 0、ウィンドウ外のフォルトは従来通り `process: fault` でプロセスを終了する。ユーザ側では `ulib` が `brk` だけを使う `#[global_allocator]` (フリーリスト方式、最初に合うブロックを分割し、解放時に隣接ブロックを併合、アラインメントは 4096 まで) と `memcpy`/`memmove`/`memset`/`memcmp`/`bcmp` を提供するので、`Vec`・`String`・`Box`・`format!` がそのまま使える (`ulib::alloc`)。確保に失敗するとパニック (`panic`、終了コード 101) になる。

無名 `mmap` は ELF・ヒープ・スタックと重ならない専用の窓 (`0x10_0000_0000`〜`0x20_0000_0000`、64 GiB) を使い、プロセスごとの VMA 表 (固定 16 エントリのコピー可能なデータ。`fork` でそのまま複製される) で領域を管理する。ページは最初に触れたときにゼロ埋めで割り当て、`munmap` (範囲内で空になったページテーブルのフレームも一緒に解放し、CR3 を再読み込みする) とプロセス終了で解放する。`PROT_READ` のページへの書き込みや穴へのアクセスは、ヒープ・スタックの範囲外と同じくページフォルトでそのプロセスだけが終了コード 142 で終了する。カーネルがユーザメモリへ書き込む系 (`read`/`stat`/`pipe`/`wait`) は、書き込み可能なページ以外 (ELF のテキストや読み取り専用の mmap) を宛先にすると -1 を返す。まだ触れていない mmap ページをシステムコールのバッファにすると -1 (ヒープ・スタックと同じ)。

`fork` はフレームごとの参照カウント (フレームビットマップの横に `u16` を 1 つずつ。「余分な所有者の数」を持ち、0 なら所有者 1 人) で共有フレームを管理する。ユーザデータのフレームはすべて `release` (最後の所有者のときだけ解放) で解放するので、親・子・孫のどれが先に終了しても、`munmap` しても、フレームは 1 回だけプールへ戻る。テーブルは起動時にフレームビットマップから連続領域として確保し、physmap 経由で参照する (動かず、ロック不要で、割り込み禁止のページフォルト経路からも使える)。

シェルの `run <file> [<file>...]` は FAT から ELF64 を開いてヘッダだけを読み (PT_LOAD のみ、ブートローダと同じ形状の手書きパーサ)、ファイルごとにプロセススロットを 1 つ使ってユーザ用ページテーブル (PML4 を新規確保し、カーネルの PML4[256] = physmap と PML4[511] = 高半分をエントリ共有) を構築する。パーサ (`kcore/src/elf.rs`、ホストで unit test 済み) は信頼境界として ET_EXEC / x86_64 であること、W+X セグメントがないこと、vaddr がページ境界かつユーザ空間 (`0x0000_8000_0000_0000` 未満) に収まること、セグメントが重ならないこと、イメージが 64 MiB 以下であること、エントリポイントが実行可能セグメント内にあることを検証し、満たさない ELF は拒否する (ヘッダは必要な部分だけを読み、プログラムヘッダは最大 64 個)。セグメントの内容はファイル全体をヒープに載せず、ページごとに `read_at` で新しいフレームへ直接読み込む。コードセグメントは RX、データは RW+NX、ユーザスタックは最上部 0x7ffff000 の 8 ページ、フレームバッファはカーネル側出力用に 1:1 (PCD) でマップ。各スロットは独自の PML4・カーネルスタック (共有 PML4[511] 内の別ウィンドウ)・fd テーブル・brk/スタック状態を持ち、TSS.RSP0 はスイッチのたびにそのスロットのスタック先頭へ更新される。遷移は合成した `InterruptFrame` (SS=0x23 / RSP=ユーザスタック / RFLAGS=0x202 / CS=0x1b) への `iretq`。

タイマ割り込み (APIC モードは LAPIC タイマ、フォールバックは PIT、100 Hz、ベクタ 32) は EOI を送って tick を数えた後、割り込み元フレームがリング3 のときだけラウンドロビンで次の実行可能スロットを選ぶ。リング0 のカーネルフレームは切り替えない: カーネルはヒープ/コンソール・FAT キャッシュ/バウンス・AHCI コマンド状態などのグローバルロックや、スロット単位の可変参照を保持している可能性があるため。そのためブロックはカーネルの途中では行わず、完了できないシステムコール (行の揃っていない `read(0)`、`sleep`、子がまだ終了していない `wait`) は syscall の出口でプロセスを Blocked にして別スロットのフレームへ切り替える。キー入力 (IRQ1 → ベクタ 33)・タイマ (ベクタ 32)・子の終了 (wait 中の親) が待機中のスロットを実行可能に戻す。したがって入力待ちの echo は他のプロセスを止めない (`run echo.elf spin_b.elf` では echo の入力待ち中も spin_b は走り切る)。実行可能なスロットが無くブロック中のスロットだけが残る間、カーネルは `sti`/`hlt` でアイドルする。IDT スタブはハンドラの返したフレーム RSP からレジスタを復元して `iretq` する。終了・リング3フォルトでは、生きている親がいればスロットを Zombie に、そうでなければ Dead にし、次の実行可能プロセスがあればそこへ切り替える。最後のプロセスが終わると、ブートスタック rsp・カーネル CR3・カーネルデータセレクタを復元し、全 Dead スロットのユーザ AS・カーネルスタックを解放し (fd は終了時に閉じ済み)、シェルへ戻る。`run` は全プロセスの完了まで待ち、読み込みに失敗した場合は作成済みスロットを破棄する。`fork` 後の exec、シェルからのバックグラウンド実行、優先度、SMP は範囲外。

プロセスは pid (単調増加、再利用なし) と親 pid (`ppid`、`run` が起動したものは 0) を持つ。終了またはフォルトで kill されたとき、生きている親がいればスロットは Zombie になり (終了コードと資源を保持し、`wait` 中の親を実行可能に戻す)、いなければ Dead になる。親は自分のカーネルスタックと CR3 の上で `wait` により Zombie を 1 つずつ回収し、ユーザ空間・カーネルスタック (PTE を消して `invlpg`) を解放する (fd は終了時に閉じ済み)。親が先に終了すると子は孤児 (`ppid = 0`) になり、終了後は Dead になる。Dead のスロット (孤児や、親が先に終了した Zombie) は、実行中のプロセスが次に `spawn` / `wait` を呼んだときに `reap_dead` が遅延回収する (シングル CPU で、その Dead スロットの `schedule` は既に別スロットへ切り替え済みのため、呼び出し側自身のスタックと CR3 の上で安全に解放できる。カーネルスタックの PTE は `invlpg` する)。これにより `sh.elf` のような長寿命のプロセスがスロットを使い果たさない。それでも残ったものはバッチ終了時に `cleanup_all_dead` がまとめて解放する (回収されなかった Zombie も同様)。`spawn` は子のユーザスタックに argv の文字列とポインタ配列を子の PML4 経由で直接書き込み (CR3 は切り替えない)、`rdi = argc`、`rsi = argv` で開始させる。
プロセスグループとコンソール tty: 各プロセスは `pgid` を持ち、`spawn` は `r10` で「継承 (0) / 新規 (`SPAWN_PGID_NEW`) / 新規かつ前景 (`SPAWN_PGID_NEW_FG`) / 既存グループへ参加」を原子的に指定する (センチネルは pid より十分大きく、実在のグループと衝突しない)。`setpgid`/`getpgid` と `kill(-pgid, sig)`、`tcsetpgrp(0, pgid)`/`tcgetpgrp(0)` があり、各プロセスはセッション ID (`sid`、boot session は 0) と制御端末フラグ (`ctty`) を持ちます。`setsid` は `sid = pgid = pid` にして制御端末を落とし、`getsid` は生きているプロセス/Zombie のセッションを返します。`fork`/`spawn` は両方を継承し、`exec` は保持します。`/dev/tty` は `ctty` が無いと開けず、`TIOCSCTTY`/`TIOCNOTTY` で付け外しできます。セッションリーダが制御端末を持ったまま終了するか、リーダが `TIOCNOTTY` すると、コンソール前景グループへ SIGHUP が送られます (既定 129)。キャリア検出はなく、コンソールは 1 つだけです。`tcsetpgrp` は pgid 0 と生きているメンバーのいないグループを拒否します (Dead/Zombie だけのグループに端末を渡すと読み手がいなくなる)。生存プロセスが 1 つもなく停止プロセスだけが残った場合、SIGCONT を送れる者がいないため `schedule` がそれらを SIGKILL します (`exit` コードは 62 ビットで、上位 2 ビットの停止/再開タグは終了時にマスクされます)。SIGTTIN を捕捉して read を繰り返すバックグラウンドプロセスは handler → read → SIGTTIN を繰り返します (POSIX 互換でプリエンプト可能)。コンソールの状態は `Sched.tty` (`kernel/src/tty.rs` の `tty::Tty`; 前景グループ `fg_pgrp`、0 = なし) で、前景グループ以外の `read(0)` は自分のグループに SIGTTIN を送って read を再実行し (ブロック/無視していれば -1)、`wake_stdin` も前景グループの待ち手だけを起こします。`tcsetpgrp` を前景グループ外から呼ぶと SIGTTOU で停止して再実行されます (シェルは SIGTTOU を無視するので端末を取り戻せる)。SIGSTOP/SIGTSTP/SIGTTIN/SIGTTOU の既定動作は停止 (`State::Stopped`: 実行されないが生きていて、`pick_next` は選ばない)、SIGCONT で再開します。停止したプロセスへの SIGKILL は状態を実行可能に戻すだけで、そのプロセス自身が次の実行時に終了して fd を閉じます (終了時に fd を閉じる不変条件は維持)。`wait` は `WUNTRACED`/`WCONTINUED` で停止/再開を 1 回だけ報告し、ステータスは `STOP_TAG \| シグナル` / `CONT_TAG` (終了コードとは区別できる上位ビット) です。親が終了したときに停止した子や、停止メンバーを残して孤児になったグループは SIGKILL されます。

### 制限・意図的な差異

- boot session の `ctty` は暗黙で、`Tty.owner_sid` は 0 から始まる。新しいセッションの `TIOCSCTTY` は、boot session のプロセスがコンソールを使い続けていても成功する (これが `ttyt ctty`/`ttyt hup` を可能にする)。`TIOCSCTTY` は boot session が使用中のコンソールを拒否しない。
- `TIOCSCTTY` はセッションリーダの全メンバーに `ctty` を立て、リーダの `TIOCNOTTY` はセッション全員から落とす。非リーダの `TIOCNOTTY` は自分だけを落とす。
- `raw_deadline` はコンソール tty に 1 つだけなので、同時に待つ 2 つの timed reader は同じ期限を共有する。

### ユーザプログラム

すべて `user/` クレートのバイナリで、FAT イメージ上に `.elf` として置かれる (`run <file>` で起動)。

| プログラム | 内容 | 主な出力 |
| --- | --- | --- |
| `hello.elf` | `ulib` 経由で挨拶を出力して終了 | `hello from user mode` |
| `crash.elf` | アドレス 0 を読んでリング3 のページフォルトを起こす。プロセスだけが終了し、シェルは動き続ける | `process: fault` |
| `probe.elf` | カーネル領域・physmap・未マップのユーザアドレスを `write` に渡し、1 バイトも漏れないことを確認 (`exec`/`chdir`/`getcwd` に渡した不正アドレスが -1 で拒否されることも確認) | `probe: no leak` (漏れれば `probe: LEAK`) |
| `echo.elf` | fd 0 から 128 バイトずつ読んで fd 1 にエコーし、改行で終了。コンソール入力では `ECHO` を切り (元の termios は終了時に復元)、カーネルとの二重エコーを避ける | 入力した行 (`run echo.elf` では 1 回だけ) |
| `heap.elf` | `brk` で 2 ページ広げ、それぞれ別ページへの書き込み/読み出しを需要マップ経由で検証 | `heap: ok` |
| `forkt.elf` | `fork` + CoW の検証 (20 項目): 戻り値と子の pid、static・スタック変数・ヒープの `Vec`・mmap ページの隔離、親が `fork` 後に書いても子が元の値を見ること (子は未書き込みの CoW スタックページへ `read` し、カーネルの書き込みが CoW を解消する)、`fork` 前に作ったパイプの継承 (`hello` と EOF)、読み取り専用 mmap を子が `mprotect` して書く、スロットが尽きる (-1) まで `fork` して全員 `wait`、孫プロセス (3 者共有)。`fork: ok` か `fork: FAIL <n>` | `fork: ok` |
| `mmapt.elf` | 無名 `mmap` の検証 (58 項目): 1 MiB の確保とゼロ・パターン確認、mmap ページからの `write`、中央 64 KiB の `munmap` と再確保、`mprotect` での読み取り専用化、不正引数 (`PROT_EXEC`・長さ 0・ずれたアドレス・窓外・カーネルアドレス・未マップ範囲) が -1、200 回の確保/解放で `brk(0)` が不変、VMA 表が満杯のときの失敗。`mmap: ok` か `mmap: FAIL <n>`。`mmapt hole` (未マップの穴に触れる) と `mmapt ro` (読み取り専用ページへ書く) はページフォルトで終了コード 142 になる | `mmap: ok` |
| `exect.elf` | `exec` とカレントディレクトリの検証 (番号付き): (1) 存在しないファイルの `exec` が -1 で続行、(2) カーネルアドレスのパスが -1、(3) `fork` した子が `args.elf p q` を `exec` し、親が status 7 を受け取る、(4) パイプを fd 1 に `dup2` して `spawn` した子が `args.elf` を `exec` し、親が `args: pid=` をパイプから EOF まで読む (fd が `exec` を越えて残る)、(5) その pid が `spawn` の返した pid と同じ (pid は `exec` で変わらない)、(6) `chdir` したカレントディレクトリが `fork`/`spawn`/`exec` を越えて引き継がれる、(7) 小さすぎる `getcwd` バッファが -1、(8)–(10) ELF でないファイル・不正な argv ポインタ・ディレクトリの `exec` が -1、(11) `..` を含む相対パスの `exec`、(12)–(13) `chdir` の失敗と正規化。`exect cloexec` は close-on-exec の (14)–(17): (14) フォーク前に `FD_CLOEXEC` を立て、`FD_CLOEXEC` でない継承 fd が新しいイメージでも使える (ヘルパが `go` を書く。これが親の EOF 検査の順序も決める)、(15) `FD_CLOEXEC` のパイプ書き込み端が `exec` の成功で閉じ、親は子がまだ生きているのに EOF を見る (`kill(pid, 0)` で確認、SIGKILL で 137)、(16) 失敗した `exec` は `FD_CLOEXEC` の fd を開いたまま残す、(17) `spawn` は `FD_CLOEXEC` の fd 1 を子に渡さない (`newwrite` は `write(1)` が失敗したときだけ 0 で終了)。`exec: ok` か `exec: FAIL <n>` (終了コード 1)、`exect cloexec` は `exec: cloexec ok`。引数付きで起動すると `exec` 先のヘルパにもなる (`exec1`/`cwd`/`exechelper`/`newwrite`) | `exec: ok` |
| `sigt.elf` | シグナルの検証 (番号付き 24 項目): SIGUSR1/SIGINT ハンドラが `kill(自分, sig)` の復帰前に実行されて処理が続く・SIGTERM を無視すれば生き残る・既定動作の子は 143・SIGKILL は捕捉できず 137・空パイプの `read` でブロック中の子がハンドラのあと `read` を再実行して完了する・子の終了で親の SIGCHLD ハンドラが走る・カーネルアドレスのハンドラ/リストアラは -1・ハンドラ内でシステムコールを呼べる・不正な `sigreturn` フレーム (カーネル rip / cs、未マップの rsp) は呼び出しプロセスを 139 で終了させ、正しく作ったフレームは受理される。`sigprocmask` の (14)–(23)、SIGHUP の既定 129 (24)): ブロックした SIGUSR1 が保留のまま (`kill` でハンドラが走らず、150 ms の `sleep` も短縮されない — 時間が観測点) で解除時にその場で配送される・`SIG_SETMASK` が変更前のマスクを返し空セットの `SIG_BLOCK` が問い合わせになる・SIGKILL はセットから落ち全シグナルをブロックした子も SIGKILL で 137・SIGTERM をブロックした子は `kill(TERM)` を生き延び解除後に 143・ブロックした SIGUSR1 は待ちを起こさず (保留中でも 150 ms の `sleep` が短縮されない。ハンドラは解除後、read の中では走らない) 読み出しは続く・不正な how/未対応ビットは -1・`fork` はマスクをコピー・`exec` はマスクを保つ・`spawn` の子は親が SIGUSR1 をブロックしていても空のマスクで始まる (`mask0`)・ハンドラ内で投稿した同一シグナルは `sigreturn` 後に配送され入れ子にならない。SIGHUP の既定動作は 129 (24)。`sigt int` は SIGINT ハンドラを登録して `sigt: waiting` を出して眠り、Ctrl-C で `sigt: caught SIGINT` を出して終了コード 0 で終わる | `sigt: in handler` (1 回) と `sig: ok` / `sig: FAIL <n>` |
| `selfstop.elf` | 自分自身に SIGSTOP を送る。カーネルシェルの `run` バッチで唯一のプロセスなら SIGCONT を送れる者がいないため、スケジューラが停止プロセスを SIGKILL してバッチは 137 で終わる。`sh` の `fg` で再開された場合は `selfstop: resumed` を表示して 0 で終了 |
| `jobt.elf` | プロセスグループ・tty・停止/再開の検証 (12 項目。11–12 はセッション: グループリーダの `setsid` は -1、`getsid(0)`/自分が一致、未知 pid は -1、fork 子は自分のセッションを作って 0 で終了): `setpgid(0,0)`/`getpgid`、未知の pid/グループは -1、`tcsetpgrp` は fd 0 と実在グループのみ (`tcgetpgrp(1)` は -1)、呼び出し側は自分の前景グループ。自分のグループに移した fork 子を停止 (`WUNTRACED` が `STOP_TAG \| SIGSTOP` を 1 回だけ報告)、再開 (`WCONTINUED` が `CONT_TAG`)、グループへの存在確認と SIGKILL (137)、停止中の子への SIGKILL (A1; 137)。`spawn` の `r10`: `SPAWN_PGID_NEW` は子に自分のグループ、0 は継承、未知のグループはスロットを消費せず -1。`SPAWN_PGID_NEW_FG` は子をコンソール前景にし、SIGTTOU を無視する呼び出し側は端末を取り戻せる。`tcsetpgrp(0, 0)` と回収済みグループは -1、`exit(1<<63 \| 7)` は 7 として回収される (停止と誤認しない)。モード: `reader` (`jobt: reader ready` の後 1 行読んで `jobt: line <行>`。バックグラウンドでは SIGTTIN で停止し、`fg` で再実行された read が行を読む)、`tty` (バックグラウンドの `tcsetpgrp` が SIGTTOU で停止し、`fg` 後に再実行が成功する)、`ttylate` (500 ms 後に同じことをして、前景の待ちが停止イベントを消費する状況を作る)、`orphan` (子を停止させて kill せず終了; カーネルの A3 が殺す)。`jobt: ok` / `jobt: FAIL <n>` |
| `ttyt.elf` | tty/セッションの回帰。モード `session` (既定。カーネルの `run` は引数を渡さないため): (1) `getsid(0)`/`getsid(self)` が自分のセッション (boot session 0)、(2) 未知 pid は -1、(3) グループリーダの `setsid` は -1、(4) fork 子 (リーダでない) は `setsid` = 0 で自分の pid をセッションにし、親は子が Zombie の間にその sid を読んでから回収する。`ttyt: session ...` と `ttyt: session ok` / `ttyt: session FAIL <n>` を出す。モード `termios` は `TCGETS`/`TCSETS` の往復後、`ICANON|ECHO|ECHOE` と `VERASE=8`/`VKILL=0x15`/`VEOF=4` を有効にして `ttyt: termios ready` を出して `read(0)` で待ち、ホストが打った行を `ttyt: termios line <行>` として表示し、元の属性へ戻して `ttyt: termios ok` を出す (テストの warm-up は `line wy`、measured は `line ac`; 失敗は `ttyt: termios FAIL <n>`)。モード `canon` は cooked 既定 (`ISIG|ICANON|ECHO|ECHOE`、標準の erase/kill/EOF) を明示して `ttyt: canon ready` を出し、1 行読んで `ttyt: canon line <行>` と `ttyt: canon ok` を出す。失敗は `ttyt: canon FAIL <n>`。モード `raw` は `ICANON|ISIG` を落として `ECHO` と `VMIN=4` を立て、`z`・`<`・ESC・Ctrl-C を 4 バイトのデータとして読み、各値を `ttyt: raw byte <n>`、最後に `ttyt: raw ok` を出す。失敗は `ttyt: raw FAIL <n>`。モード `rawtime` は `VMIN=0,VTIME=2` で入力なしの `read` が 0 になるのを待ち、`ttyt: rawtime ready`、`ttyt: timeout`、`ttyt: rawtime ok` を出す。モード `rawbytes` は `VMIN=4` で 4 バイト入力後に `ttyt: rawbytes ready`、`ttyt: rawbytes wxyz` (入力バイト)、`ttyt: rawbytes ok` を出す。モード `ctty` は fork 子で `setsid` → `/dev/tty` open = -1 → `TIOCSCTTY` = 0 → open 成功 → `TIOCNOTTY` = 0 → open = -1 を確かめ、`ttyt: ctty ok` を出す。モード `hup` はセッションリーダの終了で前景の孫に SIGHUP が届くことを確かめ、`ttyt: hup ready`、`ttyt: hup caught`、`ttyt: hup ok` を出す。 |
| `edit.elf` | vi 風のフルスクリーンエディタ。normal (`h/j/k/l`, `0`, `$`, `gg`, `G`, `x`, `i`, `a`, `o`, `O`)、insert (印字 ASCII、Enter、Backspace、Esc)、command (`:w`/`:q`/`:wq`/`:q!`)。`TIOCGWINSZ` (fallback 80x24) と VT サブセットで描画し、水平スクロール、タブ 4 スペース展開、ステータス行 (`<file> <line>/<lines> <bytes>` とモード) を持つ。行数は改行数 + (非空かつ末尾が改行でないなら 1)、空ファイルは 1 行。64 KiB / 行 1024 バイトまで。保存は target の 8.3 alias `FILE.TMP` を `O_WRONLY|O_CREAT|O_TRUNC` で書き、close (commit) → `sync` → `FILE` があれば `FILE`→`FILE.BAK` → `FILE.TMP`→`FILE` → `FILE.BAK` unlink の same-sector rename を行う。非空バッファには末尾改行を補う。失敗時は可能な限り temp を削除し、バッファを保持したままエディタに残る。起動時は `FILE.TMP`/`FILE.BAK` の recovery sweep を行い、`FILE` 優先、TMP→FILE、BAK→FILE の規則で旧版/新版に収束させる。cross-sector など回復不能なら `recovery: unresolved <path>` (テスト時) を出してファイルを残す。描画は初回だけ `ESC[2J` で消去し、以降は可視行を shadow と比較して変更行だけを CUP+EL で書き、`:w` 後は `ESC[2J` なしで全行を 1 回だけ再描画する | メッセージ行: `saved N` / `edit: cannot write` / `edit: unsaved changes`。テスト用 serial マーカー: `edit: ready 160x100` / `edit: saved N` / `edit: quit` |
| `pager.elf` | 読み取り専用フルスクリーンページャ。ファイルのみ (`stdin`/`/dev/tty` 入力は未対応)。`stat` で missing/directory を拒否し、128 KiB まで読み、大きいファイルは `pager: truncated <shown>/<size>` を出して切り詰め表示する。キーは `f`/space 次頁、`b` 前頁、`j`/`k` 行、`g`/`G` 先頭/末尾、`h`/`l` 水平、`q`/Ctrl-C/Esc 終了。`TIOCGWINSZ` (fallback 80x24)、タブ 4、非表示文字 `.`、末尾改行の幻の行なし、空ファイル 1 行。ステータスは `<file> <line>/<lines>` (+ ` truncated`) を反転表示 | `pager: ready 160x100` / `pager: ok` / `pager: truncated 131072/3145728` |
| `winsz.elf` | `TIOCGWINSZ` でコンソールサイズ (160x100) を表示し、CUP/ED/EL/SGR/DECTCEM で小さな箱を描いて VT サブセットを確認する | `winsz: 160x100` / `winsz: vt ok` |
| `fbtest.elf` | `SYS_FB_INFO` で実際の GOP モードを確認し、ユーザフレームバッファのマッピングに 32x16 のチェッカー矩形を書く | `fb: 1280x800` / `fb: map ok` |
| `inputtest.elf` | `SYS_INPUT` を `INPUT_NONBLOCK` でポーリングして QEMU 注入の PS/2 マウス移動 (dx=20, dy=10) と左ボタン (1) を確認し、次に flags 0 でブロックして 2 回目の移動 (dx=7, dy=4) を待つ (待機中にホストが注入) | `input: mouse 20 10 1` / `input: wait` / `input: blocking 7 4` / `input: ok` |
| `smpt.elf` | SMP の検証: ビジー状態の子 4 つ (`/smpt.elf child`) が `getcpu` を呼び続けて見た CPU のビットマスクを作り、2 つの CPU を見るか 3 秒経ったら終了コードにして返す。親がそれらを OR して `smp: cpus seen N of M` を出し、N が min(2, M) 以上なら `smp: ok` (そうでなければ `smp: FAIL <n>`) | `smp: cpus seen N of M` / `smp: ok` |
| `udpecho.elf` | `udpecho [ポート [回数]]` (既定ポート 7): UDP ソケットをバインドして `udpecho: listening on <port>` を出し、届いたデータグラムごとに `udpecho: <n> bytes from <ip>:<port>` を出して送信元へそのまま送り返す。回数を指定するとその数だけ処理して終了コード 0 で終わる (テストは `udpecho 7 3 &` を使う) |
| `udpsend.elf` | `udpsend <ip> <ポート> <メッセージ>`: 1 データグラムを送り `udpsend: <n> bytes to <ip>:<port>` を出す。引数不正・送信失敗は終了コード 1 |
| `nett.elf` | ソケットの検証 11 項目 (NIC 不要: バインドの規則、ソケット fd への `read`/`write`、不正ポインタ・長さ、10.0.2.15 / 127.0.0.1 へのループバックと返信、`MSG_DONTWAIT`、切り捨て、空と 1472 バイトのデータグラム、キュー上限 8 と順序、`fork` した子とのソケット共有、`recvfrom` ブロック中の SIGUSR1 (ハンドラ後に再開) と SIGINT (130)、ソケット 8 個の上限)。`net: ok` または `net: FAIL <n>` |
| `fdtest.elf` | `open`/`read`/`lseek`/`close` の動作とエラー系 (不正な flags、存在しないファイル、標準 fd への不正操作)、ディレクトリ fd (`getdents`) と `stat` (カーネル/未マップのバッファ・パスポインタが -1 で拒否されること)、書き込み経路 (不正な flags の組み合わせ、書き込み専用 fd、作成/切り詰め/追記/上書き、open 中の `unlink`、`unlink`/`mkdir`/`rmdir` のエラーと不正ポインタ) の 340 項目 (326–332 は termios/ioctl: 既定の cooked (`ISIG|ICANON|ECHO|ECHOE`、標準 erase/kill/EOF、VMIN/VTIME 0) の往復、不正 fd/要求/ポインタ、未知 lflag・予約 cc・VMIN の全体拒否、`/dev/tty` の読み書きハンドル、TIOCGPGRP/TIOCSPGRP の現在/0/未知グループと不正ポインタ、SIGTTOU を無視したバックグラウンド子の TIOCSPGRP 成功、長さ 0 のコンソール read が 0。333–335 は `TIOCGWINSZ`: fd 0 の 160x100、非コンソール/不正 fd、カーネル/未マップポインタ。319–325 はセッション: `getsid(0)`/自分、未知 pid = -1、グループリーダの `setsid` = -1、fork 子の新しいセッションを Zombie の間に親が読む、セッションリーダは `setpgid(0,0)` も親グループへの移動も -1。`kill(子, 0)` の存在確認と、close-on-exec の ABI 297–315: `open`/`pipe`/`socket` のフラグ、`fcntl` の `F_GETFD`/`F_SETFD` 往復、不正な fd/コマンド/フラグが -1、`dup`/`dup2` が新しい fd のフラグをクリア、`fork` がコピー、長さ 0 の `read` が閉じた fd で -1 (316)、`O_CLOEXEC` を付けても不正な組み合わせは -1 (317–318)、`wait` のフラグ 8 が -1 (268; 2 = WUNTRACED と 4 = WCONTINUED は有効)、を含む) (シグナル ABI のエラー、不正な `sigreturn` の 139、ファイルへの 2 MiB の 1 回の `write` を含む) (ストリーミング I/O: 777 バイトずつ書いて 1000 バイトずつ読み戻す 10 万バイトのファイル、セクタ/クラスタ境界・中間・後戻り `lseek` 後の読み出し、境界をまたぐその場の上書き、クラスタをまたぐ追記、`O_TRUNC` の書き手のデータを閉じる前に読み手が見ること (`stat` はコミットまで古いサイズ)、読み手が開いたままの `unlink`、1 MiB + 1 バイトの書き込みと読み戻し (上限なし) を含む。`exec`/`chdir`/`getcwd` への不正ポインタと読み取り専用バッファの拒否、`..` を含む相対パスの解決、FAT16 のルートディレクトリ 512 エントリを埋めて作成が -1 で失敗し、削除後に再び作れること、長いファイル名の作成・検索・一覧・削除、`dup`/`dup2`/`pipe` (不正な fd とポインタ、4096/5000 の部分書き込み、最後のライタが閉じた後の EOF、リーダのいない書き込みが -1、`dup2` が対象を閉じること) を含む) を検証 | `fdtest: ok` (失敗時 `fdtest: FAIL <n>`) |
| `vfst.elf` | VFS の回帰テスト 40 項目: devfs 1–9 (`/dev/null` の EOF/書き込み数、`/dev/zero`、`/dev/tty` の向き違い -1、フラグを無視して受け付けること、`stat`、削除/作成の拒否)、tmpfs 10–25 (4095/4096/4097 の境界、ページをまたぐ追記、`O_TRUNC` のフレーム解放 (他のハンドルの EOF/旧位置書き込み -1 を含む)、上書き/lseek/穴なし、open 中の `unlink` のデータとページ保持、mkdir/rmdir/入れ子の `getdents`、63 バイト名と 64 バイト名、256 KiB の部分書き込みと -1、1 MiB 全体上限、16 inode の枯渇と回復、マウントポイント拒否)、procfs 26–30 (一覧、`meminfo` の厳密な 2 行/項目順、`uptime` の厳密増加、`ps`/`<pid>` の pgid、読み取り専用)、`/tmp` への ELF コピーと `spawn` (31–34)。`/tmp` を空に戻して終了 | `vfst: ok` (失敗時 `vfst: FAIL <n>`) |
| `spin_a.elf` / `spin_b.elf` | マーカー (`A` / `B`) を 64 回、ビジーループを挟んで出力するプリエンプションのデモ。`run spin_a.elf spin_b.elf` で交互に出力される | `spin A done` / `spin B done` |
| `args.elf` | `args: pid=N argc=M` を出力し、続けて `argv[i]` を 1 行ずつ出力して終了コード 7 で終了 | `args: pid=N argc=M` と各引数 |
| `spawnt.elf` | `getpid`、`spawn` + `wait` (`args.elf` は status 7、`panic.elf` は任意の子待ちで status 101)、存在しないファイル/カーネルアドレスのパスの `spawn` が -1、子なしの `wait` が -1 を確認し、最後に `sleep.elf` を起動して `wait` せずに終了する (孤児) | `spawntest: ok` (失敗時 `spawntest: FAIL <n>`) |
| `pipet.elf` | パイプを作り、stdout を `dup` で退避して書き込み端を fd 1 に `dup2`、`args.elf x` を `spawn` し、stdout を戻して自分の書き込み端を閉じ、`wait` の前にパイプを EOF まで読む (fd がプロセス終了時に閉じることの回帰テスト)。出力に `args: pid=` を含むことと、`wait` の status 7 を確認 | `pipet: ok` (失敗時 `pipet: FAIL <n>`) |
| `ls.elf` | `ls [path]` (省略時 `.` = カレントディレクトリ)。ディレクトリは 1 行 1 エントリで、名前 (長いファイル名があればそれ、なければ 8.3 名) を 12 桁に揃えてサイズまたは `<DIR>` を表示 (カーネルの `ls` と同じ書式、`.`/`..` は出さない。12 桁より長い名前はサイズが右へずれるだけ)。ファイルのパスは親ディレクトリでの表示名とサイズ (`stat`) で単一エントリを表示。存在しなければ `ls: <path>: not found` で終了コード 1 | `KERNEL.ELF  ...`、`EFI          <DIR>` |
| `cat.elf` | `cat <file>...`。`open`/`read`/`write` ループで標準出力へ。存在しなければ `cat: <f>: not found`、ディレクトリなら `cat: <f>: is a directory` (終了コード 1、残りのファイルは続行) | ファイルの内容 |
| `malloct.elf` | ユーザヒープアロケータの検証: `Vec<u64>` への 1 万回 push、`format!`/`String`、`Box`、4096 アラインの確保、64 KiB 超のブロック、解放と再確保でブレークが伸び続けないこと、隣接ブロックの併合、`shrink_to_fit`/`reserve` で内容が保たれること。`malloct oom` は 256 MiB を要求してパニック (終了コード 101) する。それ以外の引数は `malloc: usage: malloct [oom]` を表示して終了コード 2 | `malloc: ok` (失敗時 `malloc: FAIL <n>`) |
| `date.elf` | `date` は `time()` を `civil_from_epoch` で変換して UTC の現在時刻を表示。`date -s <unix>` は RTC を設定して `time: set <unix>` を表示 | `date: YYYY-MM-DD HH:MM:SS` / `time: set ...` |
| `uptime.elf` | `uptime_ms()` から起動後の時間を表示 | `up S.CC s` |
| `yieldt.elf` | 自分自身を子として `spawn` し、親 (`P`) と子 (`C`) がそれぞれ 1 行出力して `yield_now()` を 20 回ずつ呼ぶ。タイマのプリエンプションに頼らず交互に出力される。親が `wait` して最後に出力 | `yield: ok` (失敗時 `yield: FAIL <n>`) |
| `busy.elf` | `busy: start` を出力したあと、システムコールなしでリング3 を回り続ける。Ctrl-C と `kill` の対象 (タイマのプリエンプションだけが効く) | `busy: start` |
| `kill.elf` | `kill [-SIG] <pid>` で `kill(pid, SIG)` を呼ぶ (SIG は番号または `HUP`/`INT`/`KILL`/`USR1`/`TERM`/`CHLD`、`SIG` 接頭辞可、省略時 `KILL`。`-0` は何も送らず pid が生きているかだけを確認する)。失敗 (-1) は `kill: <pid>: no such process` で終了コード 1、引数不正は `usage: kill [-SIG] <pid>` で終了コード 2 | なし / `kill: <pid>: no such process` |
| `killt.elf` | `kill`/プロセスグループの検証 (番号付き): (1) `sleep.elf 100000` を `spawn`、ブロックさせてから `kill` → 0、`wait` → 137、(2) `busy.elf` を `spawn`、`yield_now()` してから `kill` → 0、`wait` → 137、(3) `kill(9999)` → -1、(4) 回収済み pid の `kill` → -1、(5) 未知の pid の `setpgid` → -1、(6) `setpgid(0,0)` と `getpgid(0)`/`getpgid(自分)` が自分のグループを返す | `killt: ok` / `killt: FAIL <n>` |
| `wr.elf` | `wr [-a] <file> <語...>`: 語を空白で連結し改行を付けて書く (`-a` なしは切り詰め、`-a` は追記)。失敗は `wr: <file>: <理由>` で終了コード 1 | なし |
| `rm.elf` | `rm [-r] <file>...`: ファイル、または `-r` でディレクトリ木を削除。`rm: <f>: not found` / `is a directory` / `cannot remove` / `path too long`、`-r /` は `rm: /: refusing to remove the root`。VFS にマウント問い合わせがないため `-r` は `/dev`/`/proc` を判別できず、テストはそれらを避ける。終了コード 1 | なし |
| `mkdir.elf` | `mkdir <dir>...`: ディレクトリを作る (8.3 名または長い名前)。`mkdir: <d>: already exists` / `cannot create` | なし |
| `rmdir.elf` | `rmdir <dir>...`: 空のディレクトリを削除。`rmdir: <d>: not found` / `not a directory` / `directory not empty` | なし |
| `cp.elf` | `cp [-r] <src> <dst>`: 4 KiB ずつ読んでコピー (ファイルの `dst` は作成/切り詰め、既存ディレクトリなら `<dst>/<src の basename>`)。ソースと宛先はマウント対応の `same`/`is_ancestor_of` で開く前に比較する (`/` の FAT は ASCII 大小無視、`/tmp`・`/proc`・`/dev` は完全一致)。`cp a a` と FAT の `cp a A` は拒否され、`cp /tmp/a /tmp/A` は別ファイルを作る。`copy_file` はソースを開いた後に宛先を `O_TRUNC` するため、この字句検査が唯一のエイリアス防護である。`-r` はディレクトリ木 (深さ上限 8、ディレクトリ fd を再帰中に保持しない)。失敗は `cp: <path>: <理由>` | なし |
| `head.elf` | `head [-n N] [file]`: 先頭 N 行 (既定 10)。ファイルまたは stdin。`head: <f>: not found` / `is a directory`、ファイルは `O_RDONLY` で開く | 先頭 N 行 |
| `tail.elf` | `tail [-n N] [file]`: 末尾 N 行 (既定 10)。シークせずに読む 128 KiB の有界リング (P8 のユーザバッファ予算 128 KiB 内。1 行 512 B、N は 240 行まで)。超過は `tail: too large -n`、終了コード 1 なのでパイプでも動く。最終改行の有無を保つ | 末尾 N 行 |
| `sort.elf` | `sort [file]`: 行をバイト順に安定ソート (オプションなし)。入力は 64 KiB / 1024 行までで、超えると `sort: too large` (終了コード 1)。重複行と最終改行を保つ | ソート済みの行 |
| `mv.elf` | `mv <src> <dst>`: コピーしてからソースを削除 (マウントをまたぐ場合も同じ)。既存ディレクトリの `dst` は `<dst>/<src の basename>`。成功時 `mv: copy+unlink ok`、ディレクトリへの自己移動は実行前に拒否 | `mv: copy+unlink ok` |
| `wrnc.elf` | テスト用: `wrnc [file text]` (既定 `wrnc.txt` / `teardown`) が `close` せずに書いて終了し、プロセス終了時の書き出しを確認する | なし |
| `wc.elf` | `wc [file...]`: 標準入力 (または各ファイル) の行数・単語数・バイト数を `L W B` で表示 (複数ファイルは `L W B 名前` と `total` 行)。存在しなければ `wc: <f>: not found` | `3 14 73` |
| `grep.elf` | `grep <pattern> [file...]`: 標準入力 (または各ファイル) から、パターンを部分文字列として含む行を表示 (正規表現なし。複数ファイルは `名前:行`)。一致なしは終了コード 1 | `This is line three.` |
| `cpuhard.elf` | CPU 保護機能の検証。引数なし: RFLAGS.AC をセットしたまま `write` し、成功とユーザ側 AC の保存を確認して `cpuhard: ac ok` を出力 (カーネルが突入時に AC をクリアしている)。`cpuhard umip`: リング3 で `sgdt` を実行し、UMIP により #GP (ベクタ 13) でプロセスが終了コード 141 で終了する | `cpuhard: ac ok` |
| `sh.elf` | ユーザ空間シェル (下記「ユーザシェル `sh`」)。プロンプト `$ `、組み込み `exit [code]` / `echo` / `clear` / `help` / `pid` / `cd [dir]` / `pwd` / `exec <cmd> [args]` / `jobs` / `fg [N]` / `bg [N]` / `history` / `true` / `false`、クォート・変数・リスト・glob・履歴、行末の `&` でバックグラウンド実行、Ctrl-Z で前景ジョブを停止、それ以外の語は `/` と `/bin` から `<語>.elf` を探して `spawn` し `wait` する | `$ ` |
| `sleep.elf` | `sleep_ms(ms)` で `ms` ミリ秒 (第 1 引数、省略時 300。`sleep 50`) ブロックしてから出力して終了。待機中は他のプロセスが走り、他に無ければカーネルがアイドルする | `sleep: ok` |
| `panic.elf` | 意図的にパニックする。`ulib` 共通のパニックハンドラが stderr に `panic` を出力し、終了コード 101 で `exit` する | `panic` + `run: 'panic.elf' exited with status 101` |

### ユーザシェル `sh`

カーネル起動時に自動で (init として)、またはカーネルシェルから `run sh.elf` で起動するリング3 のシェルです (`user/src/bin/sh.rs`、ulib のみ・固定バッファでアロケータは使わない)。起動時に 1 行の挨拶 `sh: type 'help' for commands, 'exit' for the kernel shell` を出し、プロンプトは `$ ` です。1 バイトずつ `read(0)` しますが、エコーと Backspace (0x08)・`^C` は既定の cooked tty (カーネル) が行うので、シェル自身は入力バイトを書きません。1 行は最大 256 文字 (カーネル行編集器は 1024 バイトまで保持し、シェルは 256 文字だけ保存して改行まで残りを捨てる)、最大 64 トークンに分割します (パイプラインの各段の argv は最大 16)。VEOF で途中の行が返っても改行が来るまで読み続けます (POSIX のシェルと同じ)。

シェル言語: `'...'` は完全に literal、`"..."` は `$NAME` / `${NAME}` / `$?` を展開し `$`・`"`・`\` のバックスラッシュを受け付けます。クォート外のバックスラッシュは次の 1 文字を literal にします。`NAME=value` はシェル内変数 (最大 16 個、名前 32 バイト、値 255 バイト。子へは export しない。カーネルの exec に env はない)、未定義変数は空、空のコマンド語やリダイレクト先は明示エラーです。変数名が 32 バイトを超える展開や空/不正な `${...}` もエラーで、代入だけの行は直前の `$?` を保ちます。リストは `;` (常に継続)、`&&` (直前が 0)、`||` (直前が非 0) で、行末の `&` は直前のパイプラインだけをバックグラウンドにします (`a & && b` は構文エラー)。`$?` は直前のコマンドの状態です。クォート外の `*`/`?` はパスの各コンポーネントで展開し、大文字小文字規則は VFS/`Path` と同じ (FAT ルートは ASCII 大小無視、`/tmp`・`/proc`・`/dev` は完全一致)。クォートした glob 文字は literal、一致なしは元の語を残します。履歴は 32 行のリングで、実行した非空行を記録します (`history` だけの行は記録しない)。`history` は番号付きで表示し、`!!`/`!N` はクォート外だけで展開します。組み込みは `exit`/`echo`/`help`/`pid`/`cd`/`pwd`/`exec`/`jobs`/`fg`/`bg`/`history`/`true`/`false` で、パイプラインの段にはできません。矢印キー/raw line editing は未対応 (P8.4 候補) で、従来どおりカーネルの cooked editor が Backspace/erase/kill/EOF を処理します。

`sh <ファイル>` でスクリプトを実行できます。スクリプトは fd 3 以降で `O_CLOEXEC` 付きで開くため (`spawn` が引き継ぐのは 0/1/2 のみ、`exec` でも `FD_CLOEXEC` で閉じる) 子プロセスの stdin はコンソールのままで、`cat` や `echo.elf` がスクリプトの残りを読むことはありません。1 KiB ずつ読み、実行する行は対話時と同じ `$ 行` の形で表示します (空行と `#` で始まる行は表示せずスキップ)。コマンドが失敗しても継続し、EOF で `sh: script <ファイル> done` を出して終了コード 0、`exit [code]` はその場で指定コードで終了します (`done` は出ません)。`cd` はその `sh` プロセスだけに効きます。256 文字を超える行は実行せず `sh: <ファイル>: line too long` を表示します。スクリプト実行中の Ctrl-C は、その時点の前景の子プロセスだけを止め、スクリプトは次の行から続きます。スクリプトが `&` で起動したバックグラウンドジョブは、スクリプト終了後も残ります。

| 入力 | 動作 |
| --- | --- |
| `exit [code]` | 指定した終了コード (省略時 0) で `sh` を終了し、カーネルシェルの `> ` に戻る。停止中のジョブは 1 行ずつ `sh: killing stopped job [N]` と表示して SIGKILL する。0 以外ならカーネルが `run: 'sh.elf' exited with status N` を表示する |
| `echo <語...>` | 引数を空白区切りで出力 |
| `help` | 組み込みの一覧と、それ以外の語が `<語>.elf` として実行されることを表示 |
| `pid` | `sh` 自身の pid |
| `clear` | 画面を消去してカーソルを左上に戻す (`ESC[2J`)。外部の `clear.elf` は不要。組み込みなのでパイプラインの段にはできず、`>`/`>>` は他の組み込みと同じく stdout の向き先として扱う |
| `history` | 履歴を `N 行` で表示する (最大 32 行)。`!!` は直前、`!N` は絶対番号 N の行を再実行する (クォート外のみ) |
| `true` / `false` | 何も出力せず、それぞれ終了コード 0 / 1 で終わる |
| `cd [dir]` | カレントディレクトリを変える (省略時 `/`)。相対パス・`.`・`..`・連続スラッシュを使える。存在しない・ディレクトリでなければ `sh: cd: <dir>: not found` |
| `pwd` | カレントディレクトリ (正規化した絶対パス。`cd` に入力したとおりの大文字小文字で表示され、ディスク上の名前 `D1` に直したりはしない: `mkdir d1; cd d1; pwd` は `/d1`) |
| `exec <cmd> [args...]` | 下の語の検索と同じ規則で見つけたプログラムで **`sh` 自身を置き換える** (`SYS_EXEC`)。`sh` の pid・親・カレントディレクトリはそのまま。`sh` 自身の内部 fd (スクリプトファイル、退避した 0/1、リダイレクト先、パイプ端) は `FD_CLOEXEC` なので新しいイメージには漏れない。`sh` の `run` 起動なら、置き換わったプログラムが終了するとカーネルの `> ` に戻る。見つからない・失敗したら SIGINT/SIGTSTP/SIGTTIN/SIGTTOU の無視を戻して `sh: exec: <cmd>: not found` を表示し、`sh` は続く |
| `jobs` | ジョブを `[N] <pid> running <コマンド>` / `[N] <pid> stopped <コマンド>` で一覧表示 (終了済みのものは先に `[N] done (status S)` で報告して消える) |
| `fg [N]` | ジョブ N (省略時は番号が最大のもの) に端末を渡し (`tcsetpgrp`)、SIGCONT を送り、`fg: <コマンド>` を表示してから終了まで待つ (`WUNTRACED`。再び停止したら `[N] stopped <cmd>` を表示して残す)。終了コードが 0 以外なら `sh: <コマンド>: exited with status S`。ジョブがなければ `sh: fg: no current job` / `no such job` |
| `bg [N]` | ジョブ N (省略時は最大) のグループに SIGCONT を送り、バックグラウンドのまま続行する |
| その他の語 `W` | 検索規則 (下記) で見つけたプログラムを `argv = [W, 引数...]` で `spawn` し、終了を `wait` する。見つからなければ `sh: W: not found`、終了コードが 0 以外なら `sh: W: exited with status N` を表示 |

コマンドの検索規則: `/` を含む語はパスとしてそのまま使う (カレントディレクトリからの相対)。末尾が `.elf` でなく、`.elf` なしのファイルも存在しなければ `.elf` を補う。`/` を含まない語は、検索パス `/`、`/bin` (`/bin` が無ければ飛ばす) の順に `<語>.elf` (語が `.elf` で終わっていればそのまま) を探し、最初に存在するファイルを使う。カレントディレクトリは検索パスに含まれない (`./foo` と書く)。`cd` でサブディレクトリに入ってもコマンドは動き続ける。通常のコマンドとパイプラインは `fork`+`exec` ではなく従来どおり `spawn` なので、fd 0〜2 の継承と EOF の挙動は変わらない。

Ctrl-C/Ctrl-Z: `sh` は起動時に自分を独立したプロセスグループにし (`setpgid(0,0)`)、`tcsetpgrp` でコンソールを取り、SIGINT/SIGTSTP/SIGTTIN/SIGTTOU を無視する (本物のシェルと同じ)。入力待ちの Ctrl-C は前景グループの全員が SIGINT を無視しているので、カーネルが `0x03` を入力に積む ETX フォールバックになり、`^C` を表示して行を捨てる。子は `SPAWN_PGID_NEW_FG` で新しいグループとして前景になり、その間の Ctrl-C/Ctrl-Z はそのジョブだけに届く: 既定動作なら SIGINT で 130 (`sh: <語>: exited with status 130`)、SIGTSTP で停止 (`[N] stopped <語>`)。ハンドラがあれば (`sigt int`) ハンドラが走って子は生き続ける。Ctrl-Z は PS/2 の Ctrl+Z と COM1 の 0x1a の両方で届く。`kill <pid>` は SIGKILL (終了コード 137)、`kill -15 <pid>` は SIGTERM (143)、`kill -0 <pid>` は存在確認で何も送らない。

バックグラウンドジョブ: 行末の `&` (パイプライン・リダイレクションも可。組み込みは `&` を無視して前面で実行) でステージを `SPAWN_PGID_NEW` の新しいグループとして `spawn` し、待たない。`[N] <最後のステージの pid>` を表示してすぐ次のプロンプトに戻る (ジョブ表は 16 個。MAX_PROCS=8 のためシェル自身を除く同時実行は最大 7 個)。各プロンプトの前に `wait(pid, WNOHANG\|WUNTRACED)` で終了したジョブを回収して `[N] done (status S)`、停止したジョブを `[N] stopped <cmd>` と表示する。`jobs` は running/stopped を表示し、`bg [N]` は SIGCONT でバックグラウンドのまま再開、`fg [N]` は端末を渡して SIGCONT し、`fg: <コマンド>` を表示して終了を待つ。ジョブ表が満杯のときに前景ジョブが停止した場合は、到達不能なジョブを残さず `sh: too many jobs, killing stopped job` を表示してそのグループを SIGKILL・回収する。バックグラウンドの標準入力読み取りは前景グループではないので SIGTTIN で停止し、入力を盗まない (停止したジョブを `fg` すると、再実行された read がその後の行を読む)。停止したジョブを残したまま `exit` すると、`sh` は `sh: killing stopped job [N]` と表示して SIGKILL し、カーネルも孤児になった停止グループを SIGKILL する (SIGHUP はない)。

リダイレクションとパイプライン: `|` で最大 4 ステージをつなげ、`<` (先頭ステージの標準入力)、`>` / `>>` (最後のステージの標準出力。作成して切り詰め / 作成して追記) を、空白の有無にかかわらず書ける (`echo hello pipe > p.txt`、`echo more >> p.txt`、`cat p.txt | wc`、`cat demo.txt | grep line`、`wc < demo.txt`、`cat demo.txt | grep ll | wc`)。`sh` は自分の 0/1 を `dup` で退避し (退避 fd とリダイレクト先・パイプ端は `FD_CLOEXEC`)、ステージごとに `dup2` でパイプ/ファイルを 0/1 に付け替えてから `spawn` し、復元して一時 fd をすべて閉じる。子は fd 0/1/2 だけを参照渡しで継承し (3 以上は継承されない)、パイプの端は子だけが持ち、子の fd は終了時に閉じるので、親が回収する前でも EOF が正しく伝わる。`echo` などの組み込みも `>` / `>>` を使えるが、パイプラインのステージにはできない。リダイレクト先が開けなければ `sh: <file>: cannot open`、どこかのステージが見つからなければ `sh: W: not found` を表示して、すでに起動したステージを kill して回収する (何も残らない)。各ステージは同じ新しいプロセスグループに入って前景になり、Ctrl-C はパイプライン全体 (`busy | wc` など) を終了コード 130 で終了させ、最後のステージが 0 以外なら `sh: wc: exited with status 130` のように表示する。

読み取り専用ページャは `pager <file>`。例: `$ pager demo.txt` → `f`/space で次頁、`b` で前頁、`j`/`k` で 1 行、`g`/`G` で先頭/末尾、`h`/`l` で水平スクロール、`q`/Ctrl-C/Esc で終了する。ファイルだけを読み (stdin/`/dev/tty` 入力は未対応)、128 KiB を超えるファイルは `pager: truncated 131072/3145728` を出して先頭 128 KiB を表示する。テストは `big.bin` (513 行) を `f`/space/`b`/`G`/`g` で操作し、`100/513` → `199/513` → `100/513` → `415/513` → `1/513` を確認する。`G` はテスト側で shift-g として送る (テスト専用マッピング)。`serial.log` は `ESC[?25h` を落としたフィルタ済み表示で、`serial.raw` が生のシリアルログである。

フルスクリーンエディタは `edit <file>`。例: `$ edit note.txt` → `i` で挿入、文字を入力、`Esc` で normal に戻り、`:wq` + Enter で保存して終了する。`:q` は未保存の変更があると可視メッセージ行に `edit: unsaved changes` を出して拒否し、`:q!` で破棄する。`:w`/`:wq` は target の 8.3 alias `FILE.TMP` に書いて close/commit し、`sync` する。`FILE` があれば `FILE`→`FILE.BAK`、次に `FILE.TMP`→`FILE`、最後に `FILE.BAK` を unlink する。各 rename は旧名と新しいエントリが同一 512 バイトセクタにある場合だけ実行し、1 セクタ書き込みで切り替える (FAT はジャーナルなし)。失敗時は可能な限り temp を消してバッファを保持する。editor 起動時は `FILE.TMP`/`FILE.BAK` を recovery sweep し、`FILE` あり+TMP は TMP を削除、`FILE` なし+TMP は TMP→FILE (新版)、`FILE.BAK`+`FILE` は BAK を削除、`FILE.BAK`+`FILE` なしは BAK→FILE (旧版) とする。cross-sector など回復不能なら `recovery: unresolved <path>` を出してファイルを残す。描画は初回だけ `ESC[2J` で消去し、以降は可視行を shadow と比較して変更行だけを CUP+EL で書く。`:w` はマーカーで画面がスクロールしうるため、`ESC[2J` なしで全可視行と status/command 行を 1 回だけ強制再描画する。`edit: ready`/`saved N`/`quit` 行はテスト用の serial マーカーで、画面のメッセージ行とは別である。

`sh` は子の `wait` 中ブロックされるため、子 (例: `echo.elf`) が標準入力を使える。外部コマンドは常に FAT 上の `<語>.elf` なので、プログラムを増やしても `sh` の変更は要らない (`hello`、`args x y`、`spawnt`、`echo.elf`、`malloct` など)。ファイル一覧とファイル表示も外部プログラムで、`ls`、`ls efi/boot`、`ls demo.txt`、`cat demo.txt` のように使う (`ls.elf`/`cat.elf` を `sh` が `spawn` する)。テキスト処理は `head -n 2 demo.txt`、`tail -n 2 demo.txt`、`cat demo.txt | head -n 1`、`sort demo.txt` のように使う。ファイル操作は `cp`/`cp -r`、`rm`/`rm -r`、`mv` で、相対パスは `sh` のカレントディレクトリから `ulib::path` が語彙的に絶対化する。比較はマウント対応: FAT (`/`) は ASCII 大小無視、`/tmp`・`/proc`・`/dev` は完全一致なので、`cp case.txt CASE.TXT` は拒否され、`cp /tmp/case.txt /tmp/CASE.txt` は 2 ファイルになる。最上位の `open`/`stat`/`unlink`/`mkdir`/`rmdir` には元の引数 (相対なら cwd 基準) を渡し、正規化した絶対パスは比較と再帰だけに使う。したがって 252 バイトの cwd でも `head`/`cp`/`mv` は動く。再帰の子の絶対パスが 255 バイト (NUL を除く syscall 入力上限) を超える場合は `path too long` と報告し、ABI は広げない。字句比較は FAT の 8.3 短縮名 (`LONGNAME.TXT` と `LONGNA~1.TXT`) の同一性までは検出しない (既知の制限)。時刻まわりも外部プログラムで、`date`、`uptime`、`sleep [ms]` (`sleep 50`) が使える (`yieldt` は `yield` の動作確認)。長いファイル名もそのまま使える: `ls` で `long-file-name.txt` が見え、`cat long-file-name.txt`、`wr my-long-note.txt hi`、`mkdir long-dir-name`、`wr long-dir-name/inner-file.txt y`、`rm my-long-note.txt` のように指定する (別名の `~1` 形式も使える)。ファイル操作も外部プログラムで、`wr note.txt hello disk` (書き込み。`wr -a` は追記)、`cat note.txt`、`cp note.txt copy.txt`、`mkdir sub`、`wr sub/a.txt x`、`rm sub/a.txt`、`rmdir sub` のように使える (ディスクへはプログラムが `close` するか終了した時点で反映される)。

パスの解決とカレントディレクトリ: プロセスごとに最大 255 バイトの絶対パスのカレントディレクトリを持つ (他プロセスの cwd を `rmdir` しても拒否しない。FAT/tmpfs とも同じで、残った cwd 文字列は同名 inode が再利用されると新しい実体に解決されうる)。`spawn` と `fork` は引き継ぎ、`exec` は保つ。`run` とカーネルシェルは `/` から始まり、カーネルシェルにはカレントディレクトリがない (パスは従来どおり `/` 基準)。パスを取るシステムコール (`open` / `stat` / `spawn` / `exec` / `unlink` / `mkdir` / `rmdir` / `chdir`) はすべて、カーネルの 1 つの関数 `resolve_path(cwd, path)` を通る: 相対パスをカレントディレクトリに結合し、`.`・空要素・連続スラッシュを除き、`..` で直前の要素を取り除く (ルートで止まる) という**字句的な**正規化を FAT の検索より前に行う (`a/../b` は `a` が無くても `/b`)。結果が 511 バイト (255 バイトのカレントディレクトリ + `/` + 255 バイトのパス) を超えれば失敗 (実際には起こらない)。`chdir` は、正規化した結果が 255 バイトを超えるなら -1。FAT 層は生の `..` を従来どおり拒否する。ディレクトリが他プロセスのカレントディレクトリでも `rmdir` は拒否されない。

## SMP (マルチプロセッサ)

MADT で有効 (ENABLED) と示されたプロセッサ (AP) を (起動可能なだけのものはログに出して無視します)、ファイルシステムの初期化後・最初のプロセスの前に 1 つずつ起動します (`kernel/src/smp.rs`)。起動に成功すると `[os] smp: N cpus online` を出します。MADT が 1 CPU だけ、PIC/PIT フォールバック、トランポリン用の低位ページがない場合は、これまでどおり 1 CPU で動き、`smp:` の行は出ません。AP が 3 秒以内に応答しなければ、その AP を飛ばして少ない CPU のまま起動を続けます (止まりません)。

- **ビッグカーネルロック (BKL)**: すべての CPU がリング3 のプロセスを実行しますが、カーネルの処理はすべて 1 本のチケットロックで直列化されます (`kernel/src/bkl.rs`)。リング3 またはアイドルからカーネルに入るたびに取り、IDT スタブが戻り先のフレームへ `rsp` を切り替えた後で放します。プロセススロット、フレームビットマップ、FAT キャッシュ、AHCI の状態、fd テーブルなどは従来どおりこのロックの下でだけ触ります。CPU ごとのランキュー、カーネルのプリエンプション、細粒度のロック、TLB シュートダウン IPI はありません。
- **CPU ごとの状態** (`kernel/src/percpu.rs`): GDT + TSS (セレクタは全 CPU で同一)、アイドルスタック (CPU のアイドルは常にこの専用スタック・カーネル CR3 の上。終了したプロセスのカーネルスタックの上では待ちません)、#DF 用 IST スタック、LAPIC タイマ。CPU 番号は LAPIC ID から引きます (GS/`swapgs` は使いません)。ユーザプロセスは `getcpu` (33) で自分の CPU 番号を知れます。
- **スケジューラ**: 各 CPU が自分の LAPIC タイマ (100 Hz) でリング3 をラウンドロビンします。`uptime`/`sleep` の時計を進めるのはブート CPU だけです。実行可能になったプロセスは、アイドル CPU へのリスケジュール IPI (数十 µs) か次のタイマ (最大 10 ms) で拾われます。別の CPU で動いているプロセスへのシグナル/`kill` も IPI でその CPU をカーネルに入れて配送します。Ctrl-C は従来どおりブート CPU のキーボード割り込みから SIGINT として届きます。
- **TLB/CR3**: プロセスのページテーブルはそれを実行している CPU だけが書き換えます。CPU はディスパッチごとに CR3 を書き、アイドルに入る前にカーネル CR3 へ切り替えます。カーネル半分のアンマップ (プロセスのカーネルスタックの解放) は世代カウンタ `KGEN` を進め、各 CPU がロック取得直後にその世代を確認して CR3 を再読み込みします。
- **AHCI**: MSI は従来どおりブート CPU に向け、完了判定は常にどの CPU でも PxCI/PxTFD で行います (MSI は起こすためのヒントだけです)。ブート CPU は TPR で絞った `sti; hlt` の待ち、AP はポーリングです。
- **QEMU の CPU 数**: `run.sh`/`test.sh` は `SMP=${SMP:-4}` (`-smp`) を使います。`SMP=1 scripts/test.sh` で 1 CPU の経路を確認できます。

## ネットワーク

QEMU のユーザモードネットワーク (slirp) 上で、virtio-net ドライバと最小限の ARP / IPv4 / UDP スタックが動きます (`kernel/src/pci.rs`, `virtio_net.rs`, `net.rs`、checksum は `kcore::net`)。TCP・ICMP・DHCP・DNS・IPv6・フラグメント再構成はありません。

- **構成**: 静的 IP 10.0.2.15/24、ゲートウェイ (= ホスト) 10.0.2.2、MAC はデバイスから取得。`run.sh`/`test.sh` は `NET=1` (既定) で `-netdev user,... -device virtio-net-pci,...,disable-legacy=on` を付け、`NET=0` で `-nic none` に戻します (NIC なしでも従来どおり起動し、起動ログの `[os] net:` 行も出ません。ソケットはローカル配送だけ使えます)。
- **ドライバ**: virtio 1.x (modern) の PCI のみ。機能は `VERSION_1` と `MAC` だけです。キューは受信 (0)・送信 (1) の 2 本 (各 32 エントリの split virtqueue で、ディスクリプタ表・available ring・used ring をそれぞれ 1 フレームに置く)。受信バッファ 32 個と送信バッファ 16 個 (各 2 KiB) は初期化時に確保して以後解放しません。送信バッファが尽きたらパケットを捨てます (デバイスを待ちません)。デバイスは信用せず、キューサイズはちょうど 32 (それより小さければ初期化失敗)、通知オフセットと capability の長さ・位置を検証し、失敗したら `[os] net: virtio-net init failed (...)` を出して NIC なしのまま起動を続けます。バッファの所有はビットマスク (受信は投入済み、送信は送信中) で管理し、未処理でない id の完了は無視して数えます。1 回のポーリングで処理する受信フレームは最大 32 個です。
- **割り込みは使わずポーリング**: ブート CPU の 100 Hz タイマ割り込み (BKL を保持した状態) と `recvfrom` の入口で受信を処理するので、受信の遅延は最大 10 ms です。MSI-X は、MSI-X テーブルの BAR マッピングとベクタが必要な上、受信処理が BKL 配下の状態を書き換えるため専用のベクタには BKL を取る (pure でない) ハンドラが必要になり、AHCI 待ちのときの TPR ゲートと両立しないので見送りました。ポーリングパスではヒープ確保をしません (ソケット表・受信キュー・ARP 待ちスロットはすべて静的領域で、キューが満杯ならデータグラムを捨てて数えます)。
- **ARP/IPv4/UDP**: ARP 要求への応答、ARP と同一サブネットの送信元からの学習 (4 エントリ)、未解決の次ホップへの要求と再送 (10 tick ごと最大 5 回、待てるパケットは 1 つ)、IPv4 ヘッダチェックサムの生成・検証、UDP チェックサムの生成 (受信は 0 以外なら検証)。 受信側の検証: IPv4 の送信元が 0・自分自身・127/8・224.0.0.0 以上のパケットと UDP の宛先ポート 0 は捨てて数えます (送信元を偽装されると `udpecho` が自分自身へ返し続けるため)。`sendto` は 255.255.255.255 とサブネットのネットワーク/ブロードキャストアドレス (10.0.2.0, 10.0.2.255) を -1 で拒否します。ARP が解決できない宛先へ受け付けたデータグラムは、UDP の流儀で黙って捨てられます (数えます)。待機できるのは 1 つだけで、その間の 2 つ目の未解決宛先への送信は -1 です。
- **ソケット API**: システムコール 34〜37 (上の表) と `SockAddr` (`ip: u32` ホストバイトオーダ・第 1 オクテットが最上位バイト、`port: u16`、`flags: u16`)。ソケットは `FileKind::Udp` として fd テーブルに入り、最後の参照が閉じたときに解放されます。
- **試す**: `nix develop -c scripts/run.sh` でゲストの `udpecho` を動かし (`$ udpecho 7`)、ホストから `nc -u 127.0.0.1 7777` (ホストの UDP 7777 がゲストのポート 7 に転送される。`NET_PORT` で変更可) を使うと打った行がそのまま返ってきます。逆向きは、ホストで `nc -u -l 5000` を待たせ、ゲストで `udpsend 10.0.2.2 5000 hello`。自動テスト (`scripts/test.sh`) は `scripts/udp_host.py` でホスト側を担当し、`host: udp echo ok` と `host: udp recv ok` を出力します。

## ファイルシステム

`kernel/src/vfs.rs` が最小の VFS です: 静的なマウント表 (最大 8、正規化済み絶対パスとバックエンドの enum、BKL 保護、ヒープなし)、`kcore::vfs::find` による最長プレフィックス一致 (コンポーネント境界、大文字小文字は区別)、バックエンドへのマウント相対パス (`/` と `/name`)、一覧では直下のマウントが完全同名のバックエンドエントリを隠す規則 (大文字小文字を区別するので FAT の `TMP` と `tmp` マウントは共存)、および `lookup`/`list`/`open`/`read_at`/`write`/`lseek`/`size`/`commit`/`close`/`unlink`/`mkdir`/`rmdir` の enum ディスパッチです。起動ディスクに FAT があれば `/` に、さらに devfs を `/dev`、tmpfs を `/tmp`、procfs を `/proc` に常にマウントします (FAT が無くても疑似ファイルシステムは使える)。マウント名は大文字小文字を区別し (`/TMP` は `/tmp` ではない)、マウントポイントは空のディレクトリとして `stat`/`chdir`/一覧に現れ、`unlink`/`mkdir`/`rmdir` は拒否されます。`fd`・ELF ローダ・カーネルシェルの `ls`/`cat`・パス系システムコールはすべて VFS を通るため、`exec` は将来 `/tmp` のような別マウントからも実行できます。VFS 自体は I/O ごとのヒープ確保をせず、1 回のオープンあたりの確保は従来どおり (ディレクトリスナップショットと FAT の `Node`) だけです。

試す例: `ls /` (FAT の後に `dev`/`proc`/`tmp`)、`ls /dev`、`cat /proc/meminfo`、`cat /proc/ps`、`wr /tmp/a.txt hi` → `cat /tmp/a.txt` → `rm /tmp/a.txt`、`cp hello.elf /tmp/h.elf` としてから `exec /tmp/h.elf` (tmpfs 上の ELF も VFS 経由で実行できる)、`cat /dev/tty` と入力した行の書き戻し (Ctrl-C で終了コード 130)。

SATA ディスク (QEMU q35 の ICH9 AHCI コントローラ) をAHCI ドライバ (MSI 割り込み駆動、使えなければポーリング) で直接読み、その上に FAT16/FAT32 を実装している (読み書き対応)。起動ディスク (ESP を含む FAT イメージ) をそのままマウントするため、`ls` で `KERNEL.ELF` や `DEMO.TXT` が見え、`cat` で読める。8.3 名に加えて VFAT の長いファイル名 (LFN、最大 255 文字) を読み書きできる。ベアイメージと MBR パーティションレイアウトの両方を解釈する。ファイルはヒープに載せずストリーミングで読み書きする (`read_at`/`write_at`。物理的に連続するクラスタは 1 回の AHCI コマンドにまとめ、1 回の転送は最大 256 セクタ。サイズの上限は FAT の 32 ビットのサイズと空き容量だけで、3 MiB のファイルも 1 MiB を超えて切れない)。書き込みではデータをその場でディスクへ書き、サイズと先頭クラスタは `close` (最後の参照が閉じるとき、またはプロセス終了時) の `commit` で書く。同じファイルの fd は 1 つの共有状態を見るので、読み手は書き手が書いたバイトを閉じる前から現在のサイズまで読める (`stat`/`ls` のサイズは最後のコミット時点)。書き出しの順序は、データ (その場) → `commit` でのすべての FAT コピー → ディレクトリエントリ → FLUSH CACHE の後で初めて、`O_TRUNC` で残した古いクラスタ鎖を解放し (FAT をもう一度書く)、`rm`/`rmdir` なら先にディレクトリエントリ (と LFN スロット) を削除済みにしてから鎖を解放する。途中で失敗してもクラスタが漏れるだけで、エントリが解放済みクラスタを指すことはない (その代わり `O_TRUNC` での書き直しには新旧の鎖が同時に入る空き容量が要る)。途中で止まった書き込みが残しうるもの: 上書き・追記はメタデータより先にデータをその場で書くので、上書きの途中なら新旧が混ざり、追記の途中なら (FAT が先に書かれた場合) エントリのサイズより長い鎖がディスクに残ることがある (`fsck.fat` が修復する)。`O_TRUNC` での書き直しはコミットまで古いファイルが無傷で残り、止まれば新しい鎖が漏れるだけ。開いたまま `unlink` したファイルは名前がすぐ消えるがデータは最後の `close` まで読み書きでき、そのときクラスタが解放される。失敗時は、各 FAT セクタの元の内容 (最初に変更した時点で保存) でキャッシュを復元し、すべての FAT コピーへ書き戻すので、すでに書き出した割り当て (ディレクトリの拡張や `mkdir` の新しいクラスタ) も解放される。ディレクトリエントリの一部でもディスクに書いた後の失敗は巻き戻さない (宙に浮いたエントリを作らないため)。`rmdir` の空判定は、対応する有効な短い名前のエントリを持たない孤立した LFN スロットを無視する。ディレクトリのスロット数は 65536 までで、循環したクラスタ鎖でヒープを使い切ることはない。新規作成の規則: 大文字小文字を無視して有効な 8.3 名 (`note.txt` など) は従来どおり大文字の短い名前だけで保存し (LFN なし)、それ以外の有効な名前 (9 文字以上の基本名、複数のドット、`+ , ; = [ ]` や空白、非 ASCII など) は LFN エントリと一意な別名 `BASIS~N.EXT` を作る (`~1`..`~9` を試し、使い切ったらハッシュ 4 桁を使う)。`/`、NUL、制御文字、`\ : * ? " < > |`、255 文字超、末尾の空白・ドットは -1。LFN には連続した空きスロットが N+1 個必要で、FAT16 のルートに足りなければ作成は失敗し、サブディレクトリは伸びる。読むときは序数 (最後に 0x40)・短い名前のチェックサム・UTF-16 の正しさを検証し、孤立・不正な LFN は無視して 8.3 名で表示する (対になっていないサロゲートを含む名前も同様に 8.3 名へ戻す。`?` への置換はしない)。NT の小文字フラグは見ないので、`build.sh` が置く `kernel.elf` などは従来どおり `KERNEL.ELF` と表示される。パスの各要素は長い名前 (ASCII の大文字小文字を無視) または 8.3 名に一致する。FAT16 のルートディレクトリが満杯なら作成は失敗し、サブディレクトリは 1 クラスタずつ伸びる。FAT32 の FSInfo の空きクラスタ数ヒントは最初の書き込み前に「不明」(0xFFFFFFFF) にする。AHCI は WRITE DMA (0xCA) と FLUSH CACHE (0xE7) を発行する (LBA28 のみ)。コマンドの失敗・タイムアウトや `PxCI` の取り残しを見つけると、AHCI 仕様の手順 (ST を落として CR の解除を待つ → `PxSERR`/`PxIS` をクリア → CI が残るか BSY/DRQ なら COMRESET して復帰を待つ → ST を再設定) でポートを復旧し、以後のコマンドが失敗し続けないようにしている (待ちはすべて回数で打ち切る)。ディスクが読めない・マウントできない場合はパニックではなく `ahci: no disk` / `fat: not mounted` と表示する。

## 謝辞的な注記

ブート側の UEFI プロトコル呼び出しにのみ `uefi` クレート、グリフに `font8x8`、ロックに `spin` を使用しています。ページテーブル・アロケータ・割り込み制御・デバイスドライバはすべてこのリポジトリ内の手書きコードです。
