# basalt ユーザ ABI リファレンス

この文書は、basalt のリング3ユーザプログラムとカーネルの間のシステムコール ABI の**規範リファレンス**である。実装は `common/src/lib.rs`（番号・定数・共有構造体）、`kernel/src/syscall.rs`（ディスパッチ）、`crates/ulib/src/lib.rs`（`ulib` ラッパ）、`docs/design.md`（設計憲章）にある。ABI の意味とこの文書が食い違う場合は、まずこの文書と実装を一致させる（原則 10）。

外部プロジェクトからのビルド・イメージ投入・実行手順は [`docs/sdk.md`](sdk.md) を参照。

## 1. 呼び出し規約

- 命令: `int 0x80`（DPL3 の割り込みゲート）。
- レジスタ: `rax` = システムコール番号、`rdi` / `rsi` / `rdx` = 第 1〜3 引数、`r10` = 第 4 引数（`spawn`、`sendto`、`recvfrom` のみ）。戻り値は `rax`。
- エラー: `u64::MAX`（`-1`）。`ulib` は `i64` として `-1` を返す。成功時の戻り値はシステムコールごとに定義される（0、バイト数、pid、fd、アドレスなど）。
- `read` の EOF は `0`（エラーではない）。`wait_any` のタイムアウトは `-2`（`WAIT_ANY_TIMEOUT`）。`wait` の `WNOHANG` は該当なしで `0`。
- ブロックする呼び出し（`read(0)`、パイプ、`wait`、`sleep`、`wait_any`、`poll`、ソケット、`ping`、`exec`/`spawn` の再実行など）は、シグナル配送の安全点で再実行または完了する。シグナルハンドラ実行後は、特記のない限り呼び出しが再開される。
- すべてのシステムコールは BKL（ビッグカーネルロック）下のカーネル文脈で実行される。IRQ/フォルト文脈から呼ばれるものはない。
- ユーザポインタはカーネルが直接参照しない。読み取り/書き込み範囲は `validate_user_range` / `copy_from_user` / `copy_to_user` で全ページを `PRESENT|USER`（書き込み先は `WRITABLE`）として検証してから physmap 経由でコピーする。**デマンドページングはしない**（未タッチのヒープ/スタック/mmap ページは拒否される）。書き込み先が CoW ページなら検証時に必要に応じて CoW を解消する。長さ 0 の範囲は通常は成功扱い（ただし fd の有効性を先に検査するシステムコールでは不正 fd が -1 になる）。
- パス引数は NUL 終端の UTF-8 文字列で、最大 256 バイト（NUL 含む）。`path::resolve_path` でカレントディレクトリ基準に正規化され、VFS の最長マウント一致でバックエンドへ渡される。

## 2. ABI バージョンと安定性

- `common::ABI_VERSION = 2`。`int 0x80` ABI は v2（`rax` 番号、`rdi/rsi/rdx` 引数、`rax` 戻り値、`u64::MAX` = エラー）である。P15 のスレッド拡張（79–82）も呼び出し規約を変えない追加拡張なので `ABI_VERSION` は 2 のまま。
- **既存のシステムコール番号の意味は変えない。** 新しい操作は新しい番号（73 以降）を追加する。既存の定数値（`O_*`、`SEEK_*`、`F_*`、`SIG*`、`POLL*` など）も意味を変えない。
- **共有構造体は固定レイアウト**（`#[repr(C)]`、`common/src/lib.rs` の `const` サイズ/アライメントアサートで固定）。既存構造体のフィールドを追加・削除・移動する拡張はしない。拡張は新 syscall または新構造体で行う。
- `SYS_FCNTL` 38 のような既存番号へのコマンド追加は、未使用のコマンド番号を新設する形で行う（既存の `F_GETFD`/`F_SETFD` の意味は不変）。
- POSIX / libc 互換は保証しない（`docs/design.md` §2 非目標）。名前と意味はこの OS の UI の便宜であり、`errno` ベースの runtime や Linux バイナリ互換は提供しない。
- 静的リンクのみ。共有ライブラリ、動的リンク、`DYNAMIC`/`INTERP` を持たない。ABI バージョンを取得する専用 syscall は持たない（`common::ABI_VERSION` 定数で十分）。

## 3. システムコール一覧（0–82）

`ulib` 欄は `crates/ulib/src/lib.rs` の対応ラッパ（主なもの）を示す。引数は `rdi, rsi, rdx, r10` の順。戻り値は `u64`（エラーは `u64::MAX` = -1）で、`ulib` は `i64` の `-1` に変換する。

| 番号 | 名前 | 引数 | 戻り値 | `ulib` | 意味 |
| --- | --- | --- | --- | --- | --- |
| 0 | `exit` | `code` | 戻らない | `exit` | プロセスを終了する。`code` は 62 bit（上位 2 bit は `STOP_TAG`/`CONT_TAG` 用にマスク）。親が生きていれば Zombie、いなければ Dead。fd は終了時に閉じる。 |
| 1 | `write` | `fd, buf, len` | 書けたバイト数 / -1 | `write`, `write_all` | fd 1/2、書き込み可能ファイル、書き込み可能 `/dev/tty`、パイプ書き端、pty、TCP。ユーザ範囲を全検証してからコピー。stdout/stderr は 1 呼び出し 1 MiB 上限。ファイルは 4 KiB ずつコピーし、部分書込を返すことがある。パイプは最大 4096 バイト、満杯ならブロック、読み手なしは `SIGPIPE` と -1。 |
| 2 | `read` | `fd, buf, len` | 読めたバイト数 / 0 (EOF) / -1 | `read` | fd 0・`/dev/tty`・pty slave は行/バッファ/VMIN-VTIME 規則でブロック。ファイルは現在位置から、1 回最大 4096 バイト。パイプは空で書き手ありならブロック、書き手なしで 0。ソケットは `recvfrom` を使う。0 長でも不正 fd は -1。 |
| 3 | `open` | `path, flags` | fd (3 以上) / -1 | `open_cstr` | `O_RDONLY`/`O_WRONLY`/`O_RDWR` のいずれか（`O_RDONLY` は単独のみ）に `O_CREAT`/`O_TRUNC`/`O_APPEND`/`O_EXCL`（`O_EXCL` は `O_CREAT` 必須）と `O_CLOEXEC` を付ける。ディレクトリの読み取り open は `getdents` 用スナップショット fd。devfs は `O_CREAT`/`O_TRUNC`/`O_APPEND` を無視、`O_EXCL` は -1。procfs は読み取り専用。 |
| 4 | `close` | `fd` | 0 / -1 | `close` | fd を閉じる。最後の参照ならファイルを commit/close（FAT はメタデータ反映、失敗は -1）、パイプ端を閉じて相手を起こす。 |
| 5 | `lseek` | `fd, offset, whence` | 新位置 / -1 | `lseek` | 通常ファイル (FAT/tmpfs/procfs) の現在位置を `SEEK_SET` (0) / `SEEK_CUR` (1) / `SEEK_END` (2) で変更。ライブサイズ外は -1。デバイス・パイプ・ソケット・ディレクトリは -1。 |
| 6 | `brk` | `addr` | 新ブレーク / -1 | `brk` | ヒープブレークをページ境界で移動（0 は照会）。窓は `0x2000_0000`〜`0x2400_0000` (64 MiB)。ページは需要マップ。 |
| 7 | `sleep` | `ms` | 0 | `sleep_ms` | 10 ms tick に切り上げた時間だけ呼び出しプロセスをブロック。0 は即時。 |
| 8 | `getpid` | なし | pid | `getpid` | 呼び出しプロセスの pid（1 から単調増加、再利用なし）。 |
| 9 | `spawn` | `path, argv, argc, r10=pgid` | 子 pid / -1 | `spawn`, `spawn_flags` | 子プロセスを生成。`argc ≤ 16`、各引数 ≤ 256 B（NUL 込み）、合計 ≤ 4096 B。`r10`: 0 = 継承、`SPAWN_PGID_NEW` (`u64::MAX`) = 新グループ、`SPAWN_PGID_NEW_FG` (`u64::MAX-1`) = 新グループを前景化、その他 = 既存 pgid。子は fd 0/1/2 のみ継承（`FD_CLOEXEC` のスロットは空）。 |
| 10 | `wait` | `pid, status, flags` | 子 pid / 0 (`WNOHANG`) / -1 | `wait`, `wait_flags`, `wait_nohang` | 子を回収。`pid` 0 = 任意。`status` は 8 バイト u64 書き込み先（0 可）。flags: `WNOHANG` (1)、`WUNTRACED` (2)、`WCONTINUED` (4)。停止は `STOP_TAG \| sig`、再開は `CONT_TAG`。 |
| 11 | `getdents` | `fd, buf, len` | 書いたバイト数 / 0 / -1 | `getdents` | ディレクトリ fd から `DirEnt` を入るだけ返す。`len` が 1 レコード未満、非ディレクトリ、不正ポインタは -1。成功時のみエントリを消費。 |
| 12 | `stat` | `path, out` | 0 / -1 | `stat` | 16 バイト `Stat { size, kind }` を書き込む。出力ポインタを事前検証。 |
| 13 | `yield` | なし | 0 | `yield_now` | 次の実行可能プロセスへ CPU を譲る。 |
| 14 | `uptime` | なし | ms | `uptime_ms` | 起動からのミリ秒（10 ms 粒度）。 |
| 15 | `time` | なし | Unix 秒 | `time` | CMOS RTC を UTC として読んだ Unix エポック秒。 |
| 16 | （予約） | — | -1 | — | 旧 `setfg`。欠番のまま（未知番号は -1）。 |
| 17 | `kill` | `pid, sig` | 0 / -1 | `kill`, `kill_group` | シグナル配送。負の `pid` はグループ。0 は存在確認。SIGKILL/SIGSTOP は捕捉・ブロック不可。 |
| 18 | `unlink` | `path` | 0 / -1 | `unlink` | ファイル削除（ディレクトリ・マウントポイント・不在は -1）。 |
| 19 | `mkdir` | `path` | 0 / -1 | `mkdir` | ディレクトリ作成。 |
| 20 | `rmdir` | `path` | 0 / -1 | `rmdir` | 空ディレクトリ削除。 |
| 21 | `dup` | `oldfd` | 新 fd / -1 | `dup` | 同じオープンファイルの最低空き fd（0 含む）。新 fd の `FD_CLOEXEC` はクリア。 |
| 22 | `dup2` | `oldfd, newfd` | `newfd` / -1 | `dup2` | `newfd` を閉じて `oldfd` の複製にし、`FD_CLOEXEC` をクリア。`old==new` は no-op。 |
| 23 | `pipe` | `fds, flags` | 0 / -1 | `pipe`, `pipe_flags` | 4 KiB リングのパイプ。`fds` は `[u64; 2]` の書き込み先。`flags` は 0 か `O_CLOEXEC`（両端）。 |
| 24 | `mmap` | `hint, len, prot` | アドレス / -1 | `mmap`, `mmap_at` | 匿名ゼロ初期化メモリを mmap 窓 `[0x10_0000_0000, 0x20_0000_0000)` に確保。`prot` は `PROT_READ` または `PROT_READ\|PROT_WRITE`（`PROT_EXEC` 不可）。ページは需要マップ。 |
| 25 | `munmap` | `addr, len` | 0 / -1 | `munmap` | mmap 窓の範囲を解放。 |
| 26 | `mprotect` | `addr, len, prot` | 0 / -1 | `mprotect` | 既存 VMA の保護変更。 |
| 27 | `fork` | なし | 親に子 pid、子に 0 / -1 | `fork` | アドレス空間を CoW で複製し、全 fd とフラグを共有/複製。 |
| 28 | `exec` | `path, argv, argc` | 成功時戻らない / -1 | `exec` | イメージを置換。失敗時は呼び出し側不変・fd も不変。成功時 `FD_CLOEXEC` fd を閉じ、pid/親/cwd/環境を保持。 |
| 29 | `chdir` | `path` | 0 / -1 | `chdir` | カレントディレクトリを変更（最大 `CWD_MAX` = 255 B）。 |
| 30 | `getcwd` | `buf, len` | 長さ / -1 | `getcwd` | NUL 終端の絶対パスを書き込み、NUL を除く長さを返す。 |
| 31 | `sigaction` | `sig, handler, restorer` | 0 / -1 | `sigaction`, `sigaction_raw` | ハンドラ登録。`handler` は `SIG_DFL` 0 / `SIG_IGN` 1 / ユーザアドレス。SIGKILL/SIGSTOP/未知は -1。 |
| 32 | `sigreturn` | なし | 戻らない / 終了 | — | ハンドラから戻り、ユーザスタック上の `SigFrame` を検証して復元。不正フレームは終了コード 139。 |
| 33 | `getcpu` | `what` | CPU 番号 / CPU 数 / -1 | `getcpu`, `cpu_count` | 0 = 現在の CPU、1 = オンライン CPU 数。 |
| 34 | `socket` | `type` | fd / -1 | `socket_type`, `socket`, `socket_stream` | `SOCK_STREAM` (1) / `SOCK_DGRAM` (2)、任意で `O_CLOEXEC` を OR。 |
| 35 | `bind` | `fd, port` | 0 / -1 | `bind` | ソケットにローカルポート (1..65535) を割り当てる。 |
| 36 | `sendto` | `fd, buf, len, r10=SockAddr*` | 送信バイト数 / -1 | `sendto` | UDP データグラム送信（最大 `UDP_MAX_PAYLOAD` = 1472）。未バインドはエフェメラルポート。 |
| 37 | `recvfrom` | `fd, buf, len, r10=SockAddr*` | 受信バイト数 / -1 | `recvfrom` | UDP 受信。`SockAddr.flags` に `MSG_DONTWAIT` (1) を渡せる。`r10` が 0 ならブロックのみ。 |
| 38 | `fcntl` | `fd, cmd, arg` | 値 / 0 / -1 | `fcntl_getfd`, `fcntl_setfd`, `fcntl_getfl`, `fcntl_setfl`, `set_cloexec` | `F_GETFD` (1) / `F_SETFD` (2) はディスクリプタフラグ。`F_GETFL` (3) / `F_SETFL` (4) はオープンファイル状態フラグ（後述）。未知コマンド・不正値・不正 fd は -1。 |
| 39 | `sigprocmask` | `how, set` | 変更前マスク / -1 | `sigprocmask`, `sig_bit` | `SIG_BLOCK` (0) / `SIG_UNBLOCK` (1) / `SIG_SETMASK` (2)。セットは値渡しのビットマスク。未知ビットは -1（SIGKILL/SIGSTOP は落とす）。 |
| 40 | `setpgid` | `pid, pgid` | 0 / -1 | `setpgid` | プロセスグループ変更（0 = 自分/対象自身）。 |
| 41 | `getpgid` | `pid` | pgid / -1 | `getpgid` | プロセスグループ取得（0 = 自分）。 |
| 42 | `tcsetpgrp` | `fd, pgid` | 0 / -1 | `tcsetpgrp` | tty (fd 0 console または pty slave) の前景グループ設定。SIGTTOU 再実行あり。 |
| 43 | `tcgetpgrp` | `fd` | pgid / -1 | `tcgetpgrp` | 前景グループ取得（0 = なし）。 |
| 44 | `setsid` | なし | 0 / -1 | `setsid` | 新セッション（既にグループリーダなら -1）。制御端末を落とす。 |
| 45 | `getsid` | `pid` | sid / -1 | `getsid` | セッション ID（0 = 自分）。 |
| 46 | `ioctl` | `fd, request, arg` | 0 / -1 | `ioctl`, `tcgets`, `tcsets`, `tiocgwinsz`, `tiocgpgrp`, `tiocspgrp`, `tiocgkana`, `tiocskana`, `tiocsctty`, `tiocnotty` | tty 属性・winsize・前景グループ・かなモード・制御端末。不正な fd/request/pointer は -1。 |
| 47 | `rename` | `src, dst, flags` | 0 / -1 | `rename` | FAT のファイル/ディレクトリ rename（同一・クロスディレクトリ、`..` fixup 付き）と tmpfs ファイル rename。`RENAME_REPLACE` (1) で既存を置換。マウント越え・tmpfs ディレクトリは -1。 |
| 48 | `sync` | なし | 0 / -1 | `sync` | すべての dirty FAT node を commit し、FAT 全コピー/FSInfo、AHCI FLUSH CACHE を実行。 |
| 49 | `settime` | `unix_secs` | 0 / -1 | `settime` | CMOS RTC を UTC で設定（2000–2099）。任意プロセスが呼べる。 |
| 50 | `fb_info` | `out` | 0 / -1 | `fb_info` | 48 バイト `FbInfo` を書き込む。 |
| 51 | `input` | `out, max_events, flags` | イベント数 / 0 / -1 | `input` | キーボード/マウスイベントを最大 64 件コピー。flags 0 は空ならブロック、`INPUT_NONBLOCK` (1) は 0。 |
| 52 | `wait_any` | `entries, count, timeout_ms` | 準備完了 index / -2 / -1 | `wait_any` | 最大 `MAX_WAIT_ANY` = 8 の `WaitSpec` を待つ。kind: `WAIT_ANY_CHILD` 1 / `WAIT_ANY_PIPE` 2 / `WAIT_ANY_SOCKET` 3 / `WAIT_ANY_INPUT` 4。timeout 0 はポーリング、`u64::MAX` は無限、それ以外は ms（tick 切り上げ）。 |
| 53 | `shm_open` | `name, size, flags` | ハンドル id / -1 | `shm_open` | 共有メモリ作成/オープン。名前 1..31 B UTF-8、最大 8 オブジェクト、最大 256 ページ (1 MiB)。`SHM_CREATE` (1) で作成。 |
| 54 | `shm_map` | `id, hint` | アドレス / -1 | `shm_map` | shm を mmap 窓に RW 共有マップ。 |
| 55 | `shm_close` | `id` | 0 / -1 | `shm_close` | shm ハンドルを閉じる。最後のハンドルで名前/ページベース参照を解放（既存マップは有効）。 |
| 56 | `pty_open` | `out` | 0 / -1 | `pty_open` | pty ペアを割り当て、16 バイトの `[master, slave]` を書き込む（2 ペア上限）。 |
| 57 | `net_config` | `addr, netmask, gateway` | 0 / -1 | `net_config` | IPv4 インターフェース設定（ホストバイトオーダの u32）。全 0 は未設定。不正値は旧設定維持で -1。 |
| 58 | `connect` | `fd, addr` | 0 / -1 | `connect` | TCP active open（`SockAddr` 8 バイト読み取り）。ESTABLISHED までブロック。 |
| 59 | `listen` | `fd, backlog` | 0 / -1 | `listen` | バインド済み TCP を listener 化（backlog 1..8 に clamp、0 は -1）。 |
| 60 | `accept` | `fd, out` | 新 fd / -1 | `accept` | listener から接続を取り出す。`out` は書き込み可能 `SockAddr` または 0。空ならブロック。 |
| 61 | `poweroff` | なし | 成功時戻らない / -1 | `poweroff` | sync 後に ACPI S5 で電源断。sync 失敗や S5 不可は -1。 |
| 62 | `ping` | `ip, timeout_ms, out_rtt_ms` | 0 / -1 | `ping` | ICMP echo request。timeout 0 は 1000 ms、上限 10000。`out_rtt_ms` は書き込み可能 u64 または 0。 |
| 63 | `net_mac` | `buf` | 0 / -1 | `net_mac` | アクティブ NIC の MAC 6 バイトを書き込む。NIC なしは -1。 |
| 64 | `statx` | `path, out` | 0 / -1 | `statx` | 24 バイト `Statx { size, kind, mtime }` を書き込む。 |
| 65 | `utime` | `path, unix_secs` | 0 / -1 | `utime` | 通常ファイルの mtime を設定（FAT は 2 秒粒度・1980–2107 clamp）。ディレクトリ/マウント/devfs/procfs/不在は -1。 |
| 66 | `fs_info` | `out` | 0 / -1 | `fs_info` | 24 バイト `FsInfo { total_bytes, free_bytes, used_bytes }` を書き込む（ルート FAT のみ）。 |
| 67 | `alarm` | `seconds` | 前回の残り秒 | `alarm` | `SIGALRM` を `seconds` 秒後（0 = 解除、`u32::MAX` clamp）に一度。fork 子は解除、exec は保持。 |
| 68 | `poll` | `fds, nfds, timeout_ms` | ready 数 / 0 / -1 | `poll` | `PollFd` 配列（`nfds` 0..=`MAX_POLL_FDS` 16）を待つ。timeout -1 無限 / 0 即時 / >0 ms。配列は読み書き両用として事前検証。 |
| 69 | `env_set` | `name, value` | 0 / -1 | `env_set` | プロセス環境テーブル（16 エントリ）に `NAME=value` を保存。空 value は削除。 |
| 70 | `env_get` | `name, buf, len` | 値長 / -1 | `env_get` | 値 + NUL をコピーし、値長を返す。短いバッファ/不在は -1。 |
| 71 | `env_dump` | `idx, buf, len` | 行長 / 0 / -1 | `env_dump` | slot 順 idx 番目の `NAME=value` + NUL。範囲外 idx は 0。 |
| 72 | `fstatx` | `fd, out` | 0 / -1 | `fstatx` | 開いている fd の 24 バイト `Statx` を書き込む。std/pipe/pty/socket と不正 fd/ポインタは -1。 |
| 73 | `getppid` | なし | 親 pid（なしは 0） | `getppid` | 呼び出しプロセスの親 pid。カーネル `run` 直下・親死亡後・親なしは 0。失敗しない。 |
| 74 | `truncate` | `path, len` | 0 / -1 | `truncate` | FAT/tmpfs の通常ファイルサイズを `len` に変更。縮小はクラスタ/ページ解放、拡張はゼロ埋め。FAT は `len > u32::MAX`、tmpfs は `len > 256 KiB`、ディレクトリ・マウント・devfs/procfs・不在は -1。 |
| 75 | `ftruncate` | `fd, len` | 0 / -1 | `ftruncate` | 書き込み可能な FAT/tmpfs 通常ファイル fd のサイズを変更し、即座に commit。読み取り専用 fd・ディレクトリ・devfs/procfs・パイプ・ソケット・pty・不正 fd は -1。 |
| 76 | `getrandom` | `buf, len` | `len` / -1 | `getrandom` | 書き込み可能ユーザ範囲を事前検証（デマンドページなし）し、乱数で埋める。`len == 0` は 0。カーネルは CPUID 確認付き RDRAND/RDSEED、利用不可なら timer/TSC/pid 混入の ChaCha20 DRBG。 |
| 77 | `fsync` | `fd` | 0 / -1 | `fsync` | FAT ファイルは node commit + FAT 全コピー/FSInfo flush + AHCI FLUSH CACHE。tmpfs/procfs/devfs/ディレクトリ/その他の有効 fd は 0。不正/閉じた fd や flush 失敗は -1。 |
| 78 | `getsockname` | `fd, out` | 0 / -1 | `getsockname` | ソケットのローカル `SockAddr` (8 バイト) を書き込む。`ip` は設定済みインターフェースアドレス（未設定 0）、`flags` は 0。UDP 未 bind は port 0、bind 済みはその port。TCP stream は bind/エフェメラル local port（未 bind は 0）、listener は待受 port。不正 fd/非ソケット/不正・読み取り専用ポインタは -1。 |
| 79 | `clone` | `entry, arg, stack_top` | tid / -1 | `clone` | 呼び出しプロセスに新しいスレッドを作る。新しいスレッドは mm (PML4/VMA/brk)・fd 表・シグナル disposition・cwd/env/shm ハンドル・プロセス ID/グループ/セッションを共有し、カーネルスタック・tid・TLS ベース (0)・シグナルマスク (呼び出し元から継承、pending は空) を独自に持つ。`entry` から `rdi = arg`、`rsp = stack_top` (16 バイト整列、`USER_TOP` 未満) で開始し、返ってはならない。16 スロットを消費する。他に生存スレッドがあるプロセスの `fork` は -1。 |
| 80 | `futex` | `uaddr, op, val, timeout_ms (r10)` | 0 / -2 / 1 以上 / -1 | `futex`, `futex_wait`, `futex_wake` | 32 ビットユーザ語の WAIT/WAKE。`op`: `FUTEX_WAIT` 0 / `FUTEX_WAKE` 1。`uaddr` は現在マップ済みで読み取り可能な 4 バイト (1 ページ内、デマンドページなし)。待ちキーは物理アドレスなので同一 mm のスレッドと同一 shm フレームをマップした別プロセスが一致する。WAIT は値一致でブロックし、起床で 0、`timeout_ms > 0` の期限切れで -2 (`FUTEX_TIMEOUT`)、値不一致・不正で -1。`timeout_ms = 0` は無限。WAKE は最大 `val` 個起こし、起こした数を返す。 |
| 81 | `set_tls` | `base` | 0 / -1 | `set_tls` | 呼び出しスレッドの FS ベース (`IA32_FS_BASE`) を `base` (`USER_TOP` 未満の正規ユーザアドレス、0 で解除) に設定する。ユーザは `fs:` 相対アクセスで TLS を使える。文脈切替で保存・復元され、新スレッドは 0 から始まり、`fork` は継承、`exec` は 0 に戻す。 |
| 82 | `exit_group` | `code` | 戻らない | `exit_group` | 呼び出しプロセスの全スレッドを終了し、プロセスの終了コードを `code` にする。親の `wait` はプロセス単位で回収する。 |

## 4. フラグと定数

### 4.1 オープン・fd・シーク

| 定数 | 値 | 意味 |
| --- | --- | --- |
| `O_RDONLY` | 1 | 読み取り専用（`open` では単独のみ）。 |
| `O_WRONLY` | 2 | 書き込み専用。 |
| `O_RDWR` | 3 | 読み書き両用（値は `O_RDONLY \| O_WRONLY`。単一の共有位置）。 |
| `O_CREAT` | 4 | 無ければ作成。 |
| `O_TRUNC` | 8 | 既存内容を空にする。 |
| `O_APPEND` | 16 | 書き込みを常に末尾へ。 |
| `O_EXCL` | 32 | `O_CREAT` と併用時、既存なら失敗（`O_RDONLY` との併用不可）。 |
| `O_CLOEXEC` | `1 << 19` | 新 fd に `FD_CLOEXEC` を立てる。`socket`/`pipe` のフラグにも使える。 |
| `SEEK_SET` / `SEEK_CUR` / `SEEK_END` | 0 / 1 / 2 | `lseek` の起点。 |
| `F_GETFD` / `F_SETFD` | 1 / 2 | ディスクリプタフラグ取得/設定。 |
| `F_GETFL` / `F_SETFL` | 3 / 4 | オープンファイル状態フラグ取得/設定。 |
| `FD_CLOEXEC` | 1 | 成功した `exec` で fd を閉じる（スロット単位、`dup`/`dup2` でクリア、`fork` でコピー）。 |
| `MAX_FDS` | 64 | 1 プロセスの fd 枠数（0..63）。 |
| `STDIN_FILENO` / `STDOUT_FILENO` / `STDERR_FILENO` | 0 / 1 / 2 | 標準 fd。 |
| `KIND_FILE` / `KIND_DIR` | 1 / 2 | `Stat`/`Statx`/`DirEnt` の種別。 |
| `DIRENT_NAME_MAX` | 255 | `DirEnt.name` の最大バイト数。 |

`fcntl` の状態フラグ:

- `F_GETFL` はオープンファイルのアクセスモード（`O_RDONLY` 1 / `O_WRONLY` 2 / `O_RDWR` 3）に、`O_APPEND` (16) が設定されていれば OR した値を返す。非通常ファイルでは、stdin/ディレクトリ/パイプ読み端は `O_RDONLY`、stdout/stderr/パイプ書き端は `O_WRONLY`、ソケット/pty は `O_RDWR` を返す。
- `F_SETFL` は `arg` が 0 または `O_APPEND` のみ受け付ける（それ以外のビットは -1 で変化なし）。通常ファイルでは append モードを切り替え、`write` が常にライブ末尾へ書くようになる。状態フラグは共有オープンファイルに属するため、`dup`/`fork` で共有される。非通常ファイルでは `O_APPEND` を保存するが書き込み意味はない。
- `F_GETFD`/`F_SETFD` は従来どおりスロット単位の `FD_CLOEXEC` を扱う。

### 4.2 ソケット・mmap・シグナル・その他

| 定数 | 値 | 意味 |
| --- | --- | --- |
| `SOCK_STREAM` / `SOCK_DGRAM` | 1 / 2 | TCP stream / UDP datagram。 |
| `MSG_DONTWAIT` | 1 | `SockAddr.flags` の `recvfrom` 非ブロックビット。 |
| `UDP_MAX_PAYLOAD` | 1472 | UDP ペイロード上限。 |
| `PROT_READ` / `PROT_WRITE` / `PROT_EXEC` | 1 / 2 / 4 | `mmap`/`mprotect` の保護。`PROT_EXEC` は拒否（W^X）。 |
| `MMAP_BASE` / `MMAP_END` | `0x10_0000_0000` / `0x20_0000_0000` | 匿名 mmap 窓（64 GiB）。 |
| `MMAP_MAX_BYTES` | 256 MiB | 1 プロセスの mmap 合計上限。 |
| `SPAWN_PGID_INHERIT` / `SPAWN_PGID_NEW` / `SPAWN_PGID_NEW_FG` | 0 / `u64::MAX` / `u64::MAX-1` | `spawn` の `r10`。 |
| `WNOHANG` / `WUNTRACED` / `WCONTINUED` | 1 / 2 / 4 | `wait` flags。 |
| `STOP_TAG` / `CONT_TAG` | `1 << 63` / `1 << 62` | `wait` の停止/再開タグ。 |
| `RENAME_REPLACE` | 1 | `rename` で宛先を置換。 |
| `SIG_HUP` / `SIGINT` / `SIGQUIT` / `SIGKILL` / `SIGUSR1` / `SIGPIPE` / `SIGALRM` / `SIGTERM` / `SIGCHLD` / `SIGCONT` / `SIGSTOP` / `SIGTSTP` / `SIGTTIN` / `SIGTTOU` | 1 / 2 / 3 / 9 / 10 / 13 / 14 / 15 / 17 / 18 / 19 / 20 / 21 / 22 | シグナル番号（Linux 値）。`NSIG` = 24。 |
| `SIG_DFL` / `SIG_IGN` | 0 / 1 | 既定動作 / 無視。 |
| `SIG_BLOCK` / `SIG_UNBLOCK` / `SIG_SETMASK` | 0 / 1 / 2 | `sigprocmask` の操作。 |
| `SIGFRAME_STATUS` | 139 | 不正なシグナルフレームによる終了コード。 |
| `FUTEX_WAIT` / `FUTEX_WAKE` | 0 / 1 | `SYS_FUTEX` の操作。 |
| `FUTEX_TIMEOUT` | -2 | `FUTEX_WAIT` のタイムアウト戻り値（`WAIT_ANY_TIMEOUT` と同じ値）。 |
| `POLLIN` / `POLLOUT` / `POLLERR` / `POLLHUP` / `POLLNVAL` | 1 / 4 / 8 / 0x10 / 0x20 | `SYS_POLL` のイベントビット。 |
| `MAX_POLL_FDS` | 16 | `poll` の最大 fd 数。 |
| `MAX_WAIT_ANY` | 8 | `wait_any` の最大エントリ数。 |
| `WAIT_ANY_CHILD` / `WAIT_ANY_PIPE` / `WAIT_ANY_SOCKET` / `WAIT_ANY_INPUT` | 1 / 2 / 3 / 4 | `wait_any` のオブジェクト種別。 |
| `WAIT_ANY_TIMEOUT` | -2 | `wait_any` タイムアウト戻り値。 |
| `INPUT_KEY` / `INPUT_MOUSE` | 1 / 2 | `InputEvent.kind`。 |
| `INPUT_MOUSE_MOVE` / `INPUT_MOUSE_BUTTON` | 1 / 2 | マウスイベントコード。 |
| `INPUT_NONBLOCK` | 1 | `input` の非ブロックフラグ。 |
| `SHM_CREATE` | 1 | `shm_open` 作成フラグ。 |
| `ENV_MAX` / `ENV_NAME_MAX` / `ENV_VALUE_MAX` | 16 / 32 / 256 | 環境テーブル容量・名前/値バッファ長（NUL 込み）。 |
| `TCGETS` / `TCSETS` | `0x5401` / `0x5402` | `Termios` 取得/設定。 |
| `TIOCGWINSZ` / `TIOCGPGRP` / `TIOCSPGRP` | `0x5413` / `0x540f` / `0x5410` | winsize / 前景 pgrp。 |
| `TIOCSCTTY` / `TIOCNOTTY` | `0x540e` / `0x5422` | 制御端末の着脱。 |
| `TIOCGKANA` / `TIOCSKANA` | `0x5423` / `0x5424` | グローバル PS/2 かなモード取得/設定。 |
| `ISIG` / `ICANON` / `ECHO` / `ECHOE` | 1 / 2 / 8 / 0x10 | `Termios.lflag` 対応ビット。 |
| `VERASE` / `VKILL` / `VEOF` / `VMIN` / `VTIME` | 0 / 1 / 2 / 3 / 4 | `Termios.cc` のインデックス。 |
| `CWD_MAX` | 255 | `getcwd`/`chdir` の最大パス長（NUL 除く）。 |

## 5. 共有構造体レイアウト

すべて `common/src/lib.rs` の `#[repr(C)]` 定義と一致し、サイズ/アライメントは `const` アサートで固定されている。オフセットはバイト。

| 構造体 | サイズ / align | フィールドとオフセット |
| --- | --- | --- |
| `SockAddr` | 8 / 4 | `ip: u32` 0、`port: u16` 4、`flags: u16` 6。`ip` はホストオーダ（第 1 オクテットが最上位バイト）。 |
| `Stat` | 16 / 8 | `size: u64` 0、`kind: u64` 8。 |
| `Statx` | 24 / 8 | `size: u64` 0、`kind: u64` 8、`mtime: u64` 16（UTC Unix 秒、0 = なし）。 |
| `FsInfo` | 24 / 8 | `total_bytes: u64` 0、`free_bytes: u64` 8、`used_bytes: u64` 16。 |
| `DirEnt` | 264 / 4 | `size: u32` 0、`kind: u8` 4、`name_len: u8` 5、`name: [u8; 256]` 6、`_reserved: [u8; 2]` 262（常に 0）。パディングなし。 |
| `Termios` | 24 / 4 | `iflag: u32` 0、`oflag: u32` 4、`cflag: u32` 8、`lflag: u32` 12、`cc: [u8; 8]` 16。 |
| `Winsize` | 8 / 2 | `rows: u16` 0、`cols: u16` 2、`xpixel: u16` 4、`ypixel: u16` 6。 |
| `FbInfo` | 48 / 8 | `addr: u64` 0、`size: u64` 8、`stride_px: u64` 16、`width: u32` 24、`height: u32` 28、`rshift: u32` 32、`gshift: u32` 36、`bshift: u32` 40、`bpp: u32` 44。 |
| `InputEvent` | 16 / 4 | `kind: u32` 0、`code: u32` 4、`value: i32` 8、`aux: i32` 12。 |
| `WaitSpec` | 16 / 8 | `kind: u64` 0、`id: u64` 8。 |
| `PollFd` | 8 / 4 | `fd: i32` 0、`events: i16` 4、`revents: i16` 6。 |
| `SigFrame` | 192 / 8 | `ret: u64` 0、`regs: [u64; 15]` 8（`r15`..`rax`）、`rip: u64` 128、`cs: u64` 136、`rflags: u64` 144、`rsp: u64` 152、`ss: u64` 160、`signo: u64` 168、`old_mask: u64` 176、`reserved: u64` 184。 |
| `BootInfo`（ブート ABI） | 112 / 8 | `fb_addr: u64` 0、`fb_size: u64` 8、`fb_stride_px: u64` 16、`fb_width: u64` 24、`fb_height: u64` 32、`fb_rshift: u32` 40、`fb_gshift: u32` 44、`fb_bshift: u32` 48、`rsdp_addr: u64` 56（52..56 はパディング）、`physmap_base: u64` 64、`kernel_phys: u64` 72、`bitmap_addr: u64` 80、`bitmap_bytes: u64` 88、`memmap_count: u64` 96、`memmap_phys: u64` 104。 |
| `MemEntry`（ブート ABI） | 24 / 8 | `ty: u32` 0、`_pad: u32` 4、`phys: u64` 8、`pages: u64` 16。 |

## 6. `ulib` 関数との対応

`ulib` は `common` の定数・構造体を再エクスポートし、`raw_syscall` / `raw_syscall4` で生の `int 0x80` を呼べる。主なラッパ:

- 基本: `exit`, `write`, `read`, `open_cstr(&CStr, flags)`, `close`, `lseek`, `brk`, `sleep_ms`, `yield_now`, `uptime_ms`, `time`, `getpid`, `getppid`, `getrandom(&mut [u8])`, `write_all`, `puts`, `report`。
- fd/flags: `fcntl_getfd`, `fcntl_setfd`, `fcntl_getfl`, `fcntl_setfl`, `set_cloexec`, `dup`, `dup2`, `pipe`, `pipe_flags`。
- ファイル/メタデータ: `stat`, `statx`, `fstatx`, `utime`, `truncate(&CStr, len)`, `ftruncate(fd, len)`, `fs_info`, `unlink`, `mkdir`, `rmdir`, `rename`, `getdents`, `sync`, `fsync`, `poweroff`。
- プロセス: `spawn(&CStr, &[&CStr])`, `spawn_flags(..., pgid)`, `exec`, `fork`, `clone(entry, arg, stack_top)`, `exit_group`, `wait`, `wait_flags`, `wait_nohang`, `kill`, `kill_group`, `setpgid`, `getpgid`, `setsid`, `getsid`, `getcpu`, `cpu_count`, `chdir`, `getcwd`, `alarm`, `env_set`, `env_get`, `env_dump`, `set_tls`, `futex(addr, op, val, timeout_ms)`, `futex_wait(addr, val, timeout_ms)`, `futex_wake(addr, count)`。
- シグナル/待ち: `sigaction`, `sigaction_raw`, `sig_ignore`, `sig_default`, `sigprocmask`, `sig_bit`, `wifstopped`, `wstopsig`, `wifcontinued`, `poll(&mut [PollFd], i64)`, `wait_any(&[WaitSpec], u64)`, `input(&mut [InputEvent], flags)`。
- ソケット: `socket`, `socket_type`, `socket_stream`, `bind`, `connect`, `listen`, `accept`, `sendto`, `recvfrom`, `getsockname`, `ip4`, `parse_ip4`, `net_config`, `net_mac`。
- 端末/その他: `ioctl`, `tcgets`, `tcsets`, `tiocgwinsz`, `tiocgpgrp`, `tiocspgrp`, `tcsetpgrp`, `tcgetpgrp`, `tiocgkana`, `tiocskana`, `tiocsctty`, `tiocnotty`, `fb_info`, `shm_open`, `shm_map`, `shm_close`, `pty_open`, `ping`, `settime`。
- ネットワーク補助: `ulib::dns::resolve(name, server, id)` (`curl`/`ntp`/`ping` 共通の DNS A 解決。`/tmp/net.cfg` > `/NET.CFG` > `10.0.2.3:53` の優先順位、`server` で上書き可、ヒープなし)。

`ulib` の戻り値は `i64` で、カーネルの `u64::MAX` は `-1` になる。`brk`/`time`/`uptime_ms`/`getcpu`/`cpu_count` などは `u64` を返す。

## 7. 非提供と理由

以下は意図的に提供しない（`docs/design.md` §2 非目標、原則 1/6/7 と整合）。

- **`symlink` / `link`**: シンボリックリンク・ハードリンクの概念を持たない。FAT/tmpfs のファイルは名前とクラスタ/ページの直接対応で、inode リンクカウントやパス解決ループがない。必要な操作は既存の `rename` / `unlink` / ファイルコピーで代替する。
- **`setsockopt`**: ソケットオプションを持たない。UDP/TCP は固定バッファの最小実装で、タイムアウト・再利用・バッファサイズ・Nagle などの設定対象がない（`MSG_DONTWAIT` は `recvfrom` の `SockAddr.flags` で指定する）。
- **ファイル backed `mmap` / `PROT_EXEC`**: ページキャッシュを持たない原則（原則 7）と W^X（`PROT_EXEC` 拒否）のため。`mmap` は匿名ゼロ初期化メモリのみで、ELF は `exec` がストリーミングで読み込む。ファイル内容は `read`/`lseek` で扱う。
- **`exec` の `envp`**: 環境はプロセスの `Process.env` テーブル（`SYS_ENV_SET` 69 / `SYS_ENV_GET` 70 / `SYS_ENV_DUMP` 71）が持ち、`fork`/`spawn` はコピー、`exec` は保持する。`SYS_EXEC` の引数追加は既存番号の意味変更になるため行わない。
- **`clock_gettime` / `nanosleep`**: 既存の `SYS_UPTIME` 14（起動からの ms）、`SYS_TIME` 15（UTC Unix 秒）、`SYS_SLEEP` 7（ms、10 ms tick 切り上げ）で代替できる。高分解能タイマ・POSIX clock id は持たない。
- **`shutdown`**: TCP は half-close（片方向だけ FIN）を持たない。`close` が最後の参照で FIN を送り、接続状態機械は最小の FIN/ACK 処理のみを行う。
- **ABI バージョン取得 syscall**: 静的リンクでカーネルとユーザが同じ `common` クレートを共有するため、`common::ABI_VERSION` 定数で十分。実行時に動的リンク/ローダを交渉する仕組みはない。
- **POSIX スレッド/libc 互換 (`pthread_*`、`CLONE_*` フラグ、`gettid`、スレッド単位の `kill`/`wait`)**: スレッドは `clone(entry, arg, stack_top)` の独自形式で作り、`getpid` はプロセス ID (tgid) を返す。`clone` の戻り値は情報用の一意な tid で、`kill`/`wait`/`getpgid`/`getsid` はプロセス ID を取る。スレッドを個別に待つ join は futex と共有メモリでユーザ空間が行う。`procfs` はプロセス (thread-group leader) 単位で列挙する。
- **futex の PI/robust/requeue/ビットセット操作**: `SYS_FUTEX` は WAIT/WAKE の 2 操作のみ。待ち手は 16 スロットの `Process` 内の静的フィールドで、ヒープを持たない。所有権継承・ロバストリスト・requeue・複数語待ちはない。
- **TLS の自動設定 ABI**: `clone` は TLS ベースを設定しない（新スレッドは 0）。ユーザが `set_tls` で設定する。GS ベース/`swapgs` はカーネルが使わないため未提供。

## 8. エラー規約のまとめ

- 一般の失敗は `u64::MAX`（`ulib` では `-1`）。`0` は成功や長さ 0、`read` の EOF と区別する。
- 書き込み先ポインタ（`out`, `buf`）は、ファイルシステム/ソケット/プロセス状態を変更する前に書き込み可能範囲として検証する。読み取り専用ページ・カーネルアドレス・未マップ・未タッチのデマンドページは -1。
- パス不在・ディレクトリ/ファイル種別違い・マウントポイント・読み取り専用 fd・不正なフラグ/コマンド・範囲外/閉じた fd は -1。
- `getrandom` は乱数源の失敗で -1 を返さない（ハードウェア不利用時は DRBG にフォールバックし、ポインタ検証失敗のみ -1）。`getppid` は失敗しない。`fsync` は非 FAT の有効 fd で 0 を返す。
- 終了コード/シグナル: 既定のシグナル終了は `128 + sig`、リング3 フォルトは `128 + 例外ベクタ`（ページフォルト 142）。不正なシグナルフレームは 139。ユーザのスタックカナリア検査失敗 (`__stack_chk_fail`) は stderr に `stack smashing detected` を出して終了コード 101。
- `futex_wait` のタイムアウトは `-2`（`FUTEX_TIMEOUT`）、値不一致/不正ポインタは `-1`。`futex_wake` は 0 以上（起こした数）か -1。

## 9. スレッドモデル (P15)

### 9.1 プロセスとスレッド

- 全 16 スロット (`MAX_PROCS`) をプロセスとスレッドで共有する。プロセスの最初のスレッド（thread-group leader）のスロットが共有状態（PML4、VMA、brk/heap、fd 表の共有コア、shm ハンドル、cwd/env、シグナル disposition、alarm、pid/ppid/pgid/sid/ctty/comm）を持ち、他スレッドはそれらを複製フィールドとして持ち、変更時に BKL 下で同期する。各スレッドは独自のカーネルスタック、tid、FS ベース、シグナル blocked/pending、wait/poll/futex 状態を持つ。
- すべてのスレッドは同じ `pid` (tgid) を持ち、`getpid()` はそれを返す。`clone` は新しい一意な `tid`（リーダーは `tid == pid`）を返す。`kill`、`wait`、`getpgid`/`setpgid`、`getsid`/`setsid`、`/proc/<pid>` はプロセス単位。
- fd 表は共有コア (`Rc<RefCell<FdCore>>`) をスレッド間で共有し、`open`/`close`/`dup`/`dup2`/`fcntl` は全スレッドに可視。最後のスレッドのハンドルが落ちたときに `OpenFile` を閉じる（`SYS_EXIT` のスレッド終了では、そのスレッドのハンドルだけが落ちる）。
- shm ハンドル・cwd・env・シグナル disposition・alarm はプロセス共有。`mmap`/`munmap`/`mprotect`/`brk`/`shm_map`/`shm_open`/`shm_close`/`chdir`/`env_set`/`sigaction` は全スレッドへ同期される。新スレッドは `fork` ではなく `clone` で作られ、shm ハンドルは再 retain しない。

### 9.2 終了・exec・fork・wait

- `SYS_EXIT` (0) は呼び出しスレッドだけを終了する。リーダーが先に終了してもスロットは `LeaderExited` として共有状態を保持し、最後のスレッドが終了した時点でプロセスが `Zombie`（親が生存）または `Dead` になり、親の `wait` が回収する。終了コードは `exit_group`/プロセス致命的シグナルが設定されていればその値、なければ最後に終了したスレッドの `exit` コード。
- `SYS_EXIT_GROUP` (82) は全スレッドを終了させ、指定コードをプロセス終了コードにする。Blocked/Stopped の他スレッドは起こされ、Running の他スレッドには reschedule IPI を送り、各スレッドは次の安全点 (`deliver_signals`) で終了する。
- 既定動作が終了のシグナル（SIGKILL、SIGINT、SIGTERM、SIGQUIT、SIGPIPE、SIGHUP、SIGUSR1、SIGALRM）とリング3 フォルトはプロセス全体を終了させる（全スレッドに group exit）。捕捉ハンドラは選ばれた 1 スレッドだけが実行する。
- `SYS_EXEC` (28) は他に生存スレッドがあれば、まずファイル/ELF を事前検証し（不正なら何も変更しない）、他スレッドに `exec_kill` を立てて終了させ、呼び出しスレッドが最後の 1 スレッドになってからイメージを置換する（`Wait::Exec` で待つ）。リーダーでも非リーダーでも実行でき、非リーダーの場合はリーダースロットの共有状態を更新して置換する。他スレッド終了後の構築 OOM などで失敗した場合、呼び出しスレッドは旧イメージのまま -1 を受ける（他スレッドは既に終了済み）。
- `SYS_FORK` (27) はプロセスに他の生存スレッドがあるとき -1。単一スレッドでは従来どおり CoW 複製し、子は新しいリーダー (`tid = pid`)、親の FS ベースを継承する。
- `SYS_WAIT` (10) / `SYS_WAIT_ANY` の `WAIT_ANY_CHILD` はプロセス単位。子プロセスの最後のスレッドが終了するまでブロックし、プロセスごとに 1 回だけ回収する。

### 9.3 シグナル

- disposition (`handler`/`restorer`) はプロセス共有。`sigprocmask` の blocked マスクと pending はスレッド単位。
- プロセス宛てシグナル（`kill(pid)`、`kill(-pgid)`、tty の Ctrl-C/Ctrl-Z/SIGTTIN/SIGTTOU/SIGHUP、SIGCHLD、SIGALRM）は、block していない生存スレッドを 1 つ選んで配送する（リーダーを優先）。全スレッドが block していればリーダー（または最初の生存スレッド）に pending として残る。`SIGKILL` と既定終了シグナルはプロセス全体を終了させる。
- `SIGPIPE` は呼び出しスレッドに直接 post する。
- `SIGCONT` はプロセスの停止中スレッドをすべて再開する（捕捉ハンドラがあれば 1 スレッドに配送）。停止シグナル (SIGSTOP/SIGTSTP/SIGTTIN/SIGTTOU) は配送先のスレッドだけを停止する（POSIX のプロセス全体停止とは異なる文書化された差分。`wait` は停止したスレッドを持つプロセスを停止として報告する）。
- `clone` の子は呼び出し元の blocked マスクと disposition を継承し pending は空。`fork` の子は blocked と disposition を継承し pending は空。`exec` は blocked/pending を保持し捕捉ハンドラを既定に戻す。`spawn` の子は空マスク・既定 disposition。

### 9.4 futex

- `SYS_FUTEX` の待ちキーはユーザ語の物理アドレス（ページ内オフセット込み）。同一 mm のスレッドだけでなく、同じ shm フレームを別の仮想アドレスにマップした別プロセス間でも一致する。
- `uaddr` は現在のページテーブルで `PRESENT|USER` かつ読み取り可能でなければ -1（デマンドページングしない）。4 バイトが 1 ページに収まる必要がある。
- `FUTEX_WAIT`: 語が `val` と一致しなければ -1。一致すれば待ち状態 (`Wait::Futex`) に入り、`FUTEX_WAKE` で 0、タイムアウトで -2。シグナルでハンドラが走って再実行された場合も元の期限を保つ。`timeout_ms = 0` は無限。
- `FUTEX_WAKE`: そのキーで待っている最大 `val` 個を起こし、起こした数を返す。待ち手は `Process` の静的フィールド (16 スロット) のみで、ヒープを使わない。
- 制限: PI/robust/requeue/複数語待ちなし。スレッドの join はユーザ空間が futex と共有メモリで行う。

### 9.5 TLS と SMP

- `SYS_SET_TLS` は `IA32_FS_BASE` を設定する。`activate`/`go_idle` が各スレッドの FS ベースを MSR から保存・復元し、`scheduler_start` は最初のスレッドの FS ベースを `mov fs, ax` の後に `wrmsr` で設定する。`fork` は親の FS ベースを継承し、`exec` と新スレッドは 0 から始まる。GS ベースはカーネルが使わない。
- 同一プロセスのスレッドは複数 CPU で並行実行できる。共有 PML4 の PTE を変更する操作 (`munmap`/`mprotect`/CoW ブレーク/shm ロールバック) は `VEC_TLB` (0x43) の純粋ベクタ IPI で他 CPU の TLB をシュートダウンし、BKL 待ちの CPU は取得直後の `sync_kgen` で CR3 を再ロードして追随する。同一ページへの競合デマンドフォールト/CoW フォールトは BKL 下で PTE を再確認して再実行する。
- 制限: スレッドの CPU アフィニティなし。`WRFSBASE`/`WRGSBASE` は有効化しない（TLS は syscall 経由）。スレッドはプロセスごとに `procfs` に個別表示されない。
