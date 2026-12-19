# basalt 設計憲章

この文書は basalt の**規範**である。`README.md` は現在の機能と使い方、`AGENTS.md` は現在の実装と不変条件を説明する。現在の実装状態は `README.md`/`AGENTS.md` を正とし、将来の方向と規範はこの文書を正とする。設計判断が衝突した場合、この文書が優先する。規範は「〜する / 〜しない」で書き、例外は第 6 節の決定ログに残す。

## 1. 目的

basalt は、作者が日常のテキスト作業を Unix 風 CUI で行え、将来は自作 GUI と外部ネットワークへ拡張できる、軽量で決定的な個人用 OS である。

成功条件は次の 4 つとする。

- **(a) 5 日間の dogfood**: 連続 5 日、この OS だけをローカル作業 (ノート、README、ファイル管理、ジョブ) に使い、データ損失がゼロである。毎日の作業ログと、クラッシュなしの通常使用の終了後にホスト側で `fsck.fat -n` を実行し、**完全に clean** であることで確認する。
- **(b) 5 シャード + ホストテスト**: `scripts/test.sh` の `boot/kern/sh/fs/net` がすべて通り、`scripts/unit.sh` が通り、同じ入力で同じ結果になる。`test: OK` と frames のリークなしを必須とする。
- **(c) メモリ予算**: 約 7 MiB（1,800 frames 前後、fb 除く）の実測基準をもとに、frames は CUI 8 MiB 以下、GUI 16 MiB 以下、net は GUI 後から 1 MiB 以下の増分に収める (frames 総計 17 MiB 以下)。この基準は環境ごとの測定値であり、±数十 frames 程度は変動する。GOP framebuffer は別計上とする。メモリ削減パス後 (P12 後) の実測は boot/kern/sh/fs/net = 1665/1667/1670/1671/1665 frames (約 6.5-6.6 MiB、fb 別) で、基準よりさらに約 175 frames (700 KiB) 低い。P13 の TCP 追加後は boot/kern/sh/fs/net = 1703/1705/1708/1709/1703 frames (約 6.7 MiB、fb 別; P12 後から +38 前後) で、基準より約 97-100 frames 低い。P13.1 の curl はユーザ空間プログラムのみで、frames を増やさない。
- **(d) 差し替え可能性**: base image のアプリ/サービス (エディタ、コンポジタ、netd など) を別実装に差し替えても、カーネルを再ビルドせずに起動できる。kernel/ABI 契約の回帰テストは共通に通り、アプリ固有テストは差し替え先の仕様に従う。

予算の基準: `meminfo` の frames (4 KiB 単位) と、`fb_info` の stride × height から計算する fb バイト数を分けて扱う。以下の CUI/GUI/net の MiB は frames を指し、fb を含めない。1024×768 の fb は約 3 MiB、1280×800 は約 4 MiB を別枠とする。

(a) を満たせない間は、GUI とネットワークを主線にしない。機能追加より先に、日常使用の摩擦を直す。

## 2. 非目標

次はこの OS の目的ではない。実装しない。

- Linux/POSIX のバイナリ互換・ソース互換を目標にしない。POSIX 風の名前と意味は UI の便宜であり、互換性を保証しない。
- libc を提供しない。動的リンク、共有ライブラリ、`errno` ベースの runtime を持たない。
- マルチユーザ、UID/GID、ログイン、パスワード、ACL を実装しない。
- coreutils/busybox を移植しない。コマンドは必要なものだけ自前で書く。
- GUI ツールキット、GPU ドライバ、アニメーション、透明/ぼかしを実装しない。
- パッケージマネージャ、既存アプリの移植、X11/Wayland を実装しない。
- フルマイクロカーネルの純粋性を追わない。カーネル内サービスを許す。
- TCP は P13 で最小 STREAM ソケットとして実装済み (下記)、P13.1 で `curl.elf` による HTTP/1.1 アクセスを提供する (下記)。TLS は当面実装しない。
- object store への移行、capability/handle/namespace への全面書き換えを現時点で行わない。再検討条件は決定ログに置く。

## 3. 設計原則

| # | 原則 | だからこう決める | チェック |
|---|---|---|---|
| 1 | **Unix は UI、基盤は独自** | コマンド名、argv、パイプ、リダイレクト、ジョブ制御は Unix 風に保つ。ABI と実装はこの OS の都合で決め、POSIX 互換のための syscall を追加しない。 | 新コマンドは文書化された ABI だけを使う。libc/POSIX ヘッダを持ち込まない。`test.sh` はコマンド意味論を検査し、POSIX 適合は検査しない。 |
| 2 | **mechanism と policy を分ける** | P8–P13 の目標として、カーネルはフレーム、プロセス、最小 IPC、IRQ、ブートストラップ用ドライバを提供する。P10 で shm/fb map/input/pty、P12–P13 で socket の機構を追加する。フォーカス、配置、DHCP/DNS、ジョブ編成はサービス/アプリが決める。 | カーネル差分にウィンドウ配置・フォーカス・DHCP の状態が入らない。入ったらレビューで拒否する。サービスを差し替えて同じ app test が通ることを確認する。 |
| 3 | **境界を先に引き、移動は後で** | fs/socket/display/input のインターフェースを先に定義する。実装は当面カーネル内にあってよい。後でユーザ空間へ移しても ABI を変えない。 | provider を差し替えて同じテストが通る。カーネル内実装と将来サービスが同じ ABI を使う。 |
| 4 | **アプリをコアに入れない** | shell、editor、pager、ファイルツール、ターミナルエミュレータは base image のアプリ。compositor、netd、pty、supervisor はサービス。base-image のアプリ/サービスをカーネル/rt にリンクしない。カーネル内蔵シェルは開発/復旧用の例外とする。 | manifest に列挙する。base-image のアプリ/サービスがカーネル build に含まれない。kernel shell は例外として明示する。アプリを抜いたイメージでも起動して復旧 shell が出る。 |
| 5 | **base image はマニフェスト** | base image の内容は `image/manifest` で宣言する。build は manifest だけを入力にし、暗黙のファイル列挙をしない。P8 で導入する。 | manifest と image 内容が一致し、ファイル順/レイアウトが決定的である (bit-for-bit の再現性は目標にしない。mformat/mcopy の時刻/volume ID による)。エディタを差し替えても kernel hash が変わらない。 |
| 6 | **no libc、静的 rt、安定 ABI** | rt は no_std の静的ランタイム。各アプリに静的リンクする。共有 libc、動的リンク、共有ライブラリを持たない。ABI はバージョン化し、既存の番号は意味を変えない。新しい操作は新しい番号を追加する (例: 複数待ちは `wait_any`)。「既存 syscall の意味を守る」は既存の意味を壊さないという意味で、追加を禁止しない。 | バイナリに `DYNAMIC`/`INTERP` がない。`rt` 以外の共有ライブラリがない。ABI テストが通る。 |
| 7 | **軽量** | 静的テーブルを優先し、ページキャッシュを持たない。I/O ごと/フレームごとのヒープ確保をしない。予算を超える変更を入れない。 | `meminfo` の frames と `fb_info` のバイト数を予算と比較する。I/O/フレーム経路にヒープ確保がないことはコードレビューとホストテストで確認する。超過は失敗にする。 |
| 8 | **決定論的テスト** | 全ての振る舞いに serial 検査を持たせる。ホストテストは純粋ロジックに置く。5 シャード + host tests を必須ゲートにする。ゲストに乱数/ホスト時計を持ち込まない (boot シャードの文書化された sleep/uptime を除く)。 | `scripts/test.sh` の 5 シャードが `test: OK`。`scripts/unit.sh` が通る。frames の free 数がリークなく一致する。CI が同じ順で通る。 |
| 9 | **故障は隔離し、再起動する** | アプリ/サービスの故障でカーネルを panic させない。supervisor が再起動する。コンポジタが死んだらコンソールへ戻る。ユーザ空間の fault はそのプロセスだけを終了する。 | crash 注入で他プロセスとカーネルが生存する。compositor kill 後に再起動またはコンソール復帰を serial で確認する。 |
| 10 | **文書と不変条件を同期する** | 振る舞いを変えるコミットは `README.md`、`AGENTS.md`、この文書の該当箇所を同じコミットで更新する。設計判断は決定ログに残す。 | レビューで docs 更新を確認する。決定ログにない設計変更を拒否する。 |

## 4. アーキテクチャ

basalt は次の 5 層で構成する。依存方向は **app → rt → kernel**、**service → rt**、**image → manifest** とし、ABI は独立した層ではなく `common` の syscall 番号/型で定義する。逆依存を作らない。

| 層 (P8–P13 の目標) | 契約 | 差し替え |
|---|---|---|
| **kernel** | プロセス、CPU、メモリ、最小 IPC (パイプ・待ち合わせ)、IRQ、ブートストラップ用ドライバ (AHCI、virtio-net、PS/2、serial、framebuffer) を持ち、P10 で shm/fb map/input/pty、P12–P13 で socket を追加する。VFS と UDP は fs/socket インターフェースの裏でカーネル内に置く。 | 実行時には差し替えない。ABI の範囲で再ビルド/再起動する。base-image のアプリ/サービスをリンクしない。カーネル内蔵シェルは復旧用の例外。 |
| **rt** | no_std の静的ランタイム。syscall ラッパー、アロケータ、argv、整形、ファイル/tty/stream/socket I/O を提供する。現行 `ulib` を発展させる。 | アプリごとに静的リンクし、ビルド時に差し替える。ABI だけに依存する。 |
| **services** | compositor、netd、pty、supervisor。ユーザ空間で動き、supervisor が再起動する。 | base image の manifest で差し替える。カーネルを再ビルドしない。 |
| **apps** | shell、editor、pager、ファイルツール、ターミナルエミュレータ。ユーザ空間で動く。 | base image の manifest で差し替える。カーネルを再ビルドしない。 |
| **image** | manifest とファイル群。base image の内容を宣言し、build の入力になる。 | 差し替え可能。manifest と内容が一致し、ファイル順/レイアウトが決定的である。 |

現状 (2026-12-19): kernel は frames/process/最小 IPC/IRQ/AHCI/virtio/PS2/serial/fb console を持ち、P10 の `SYS_FB_INFO` (ユーザフレームバッファ map)、`SYS_INPUT` + PS/2 マウス/キーボード (イベントリング)、`SYS_WAIT_ANY`、`SYS_SHM_*` (最大 1 MiB)、`SYS_PTY_OPEN` (2 ペア) を実装済みで、`SOCK_STREAM` は P13 の最小 TCP ソケットとして実装済み。P11 として `MAX_PROCS` を 16 にし、ユーザ空間の compositor (`comp.elf`, service) と 2 つの terminal (`term.elf`, app) が 640x400 32bpp shm サーフェス 2 枚を 1280x800 fb にタイル表示し、pty slave 上の `sh.elf` を GUI から操作する。P12 として `MAX_SOCKETS` を 16 にし、UDP のリミテッド/サブネットブロードキャスト送受信と `SYS_NET_CONFIG` 57 を追加し、ユーザ空間の `netd.elf` (service) が slirp との実 DHCP 交換で設定し、fake host DNS responder に対する DNS A クエリと `SYS_WAIT_ANY` ソケット待ちを提供する。P13 として `MAX_TCP_CONNS`=16 (各 RX/TX 4 KiB リング、合計 132 KiB `.bss`) と `MAX_TCP_LISTENERS`=4、`SYS_CONNECT` 58 / `SYS_LISTEN` 59 / `SYS_ACCEPT` 60、STREAM の read/write/close と `WAIT_ANY_SOCKET` を実装し、`tcpt.elf` と `scripts/tcp_host.py` がホスト echo/HTTP/guest listener と接続拒否・16 本上限を検査する。フレーム参照カウント表は `u8` 化して 512 MiB で 64→32 フレームに削減した。さらにメモリ削減パスとして boot loader の kernel.elf 全読み `Vec` を廃止してヘッダ/phdr/セグメントを UEFI ファイルから直接ストリームし、`BOOTINFO_PAGES` 4 (16 KiB)・ブートスタック 16 ページ (64 KiB)・ブート CPU の重複 #DF スタック削除・AHCI IDENTIFY フレーム解放・FAT バウンス 16 フレーム (128 セクタ)・shm/tmpfs のフレーム番号 `u32` 化・初期ユーザスタック 2 ページ (8 KiB; 64 ページまで順不同フォルトで需要成長) を適用した。実測 used frames は boot/kern/sh/fs/net = 1665/1667/1670/1671/1665 (fb 別) で、P12 の 1840/1842/1845/1846/1840 から全シャードで 175 frames (700 KiB) 減少した。P13 の TCP テーブル (132 KiB `.bss`) とコード追加後は boot/kern/sh/fs/net = 1703/1705/1708/1709/1703 frames (fb 別) で、16 MiB 予算内に収まる。P13.1 としてユーザ空間の `curl.elf` が HTTP/1.1 (GET/HEAD、リダイレクト、chunked、DNS) を提供し、`netd dhcp` が `/tmp/net.cfg` に `ip`/`gw`/`dns` を書く。VFS/UDP はカーネル内にある。supervisor はまだない。base image は `image/manifest` で宣言し、shell は引用・変数・glob・`;`/`&&`/`||`・履歴を持つ。固定上限は 16 プロセス、64 fd、16 ジョブ、16 UDP ソケット、16 TCP 接続、4 TCP listener、1 物理コンソール、2 pty ペア、shm オブジェクト 8 / プロセスあたりハンドル 4。ABI は `int 0x80`、0-60 の 61 番号のうち 16 は予約で、60 個が定義済み。P13/P13.1 で TCP と HTTP クライアントを追加済みで、P14 以降で残りの機能 (TLS を含む) を追加する。

- カーネルはプロセス/メモリ/最小 IPC/IRQ/ブートストラップ用ドライバを**今は保持する**。VFS/UDP は fs/socket インターフェースの裏でカーネル内に置く。実装をユーザ空間へ移す場合も、ABI とアプリのテストを変えない。
- compositor、netd、pty、editor はサービス/アプリとして扱う。GUI のポリシー (フォーカス、配置、入力ルーティング) をカーネルに置かない。
- pty は GUI 端末セッションを管理するサービスとする。カーネルの tty 行編集を再利用し、master/slave の割り当てと寿命を持つ。既存 shell の termios/ジョブ制御をそのまま使う。
- カーネルの内蔵シェルは開発/復旧用のフォールバックであり、通常の UI ではない。通常はユーザ空間の shell を使う。
- カーネルはアプリ/サービスをリンクしない。アプリはカーネル内部シンボルを参照しない。
- エディタは base image に同梱するアプリであり、コア機能ではない。エディタがなくても起動/復旧できる。
- tty の行編集は端末の機能として残す。全画面エディタは base image のアプリであり、両者は別物である。

## 5. 借用する設計思想

| 系統 | 借りる | 借りない |
|---|---|---|
| **Unix** | CLI、argv、プロセス/fd/シグナル、パイプ、リダイレクト、ジョブ制御。 | ambient な root/uid、POSIX ABI 互換、モノリシックなドライバ政策。 |
| **Mach** | task/port/message の発想、bootstrap の考え方。 | port right の複雑さ、IPC 性能の犠牲、今のマイクロカーネル化。 |
| **Plan 9** | プロセスごとの名前空間、単純なテキストプロトコル、サービスを合成する発想 (将来)。 | 今の 9P/全ファイル化、グローバルな名前空間。 |
| **Fuchsia** | component manifest、capability routing、ユーザ空間サービスの境界。 | Zircon、capability への全面書き換え、今の driver framework。 |
| **Erlang/OTP** | supervisor、let-it-crash、再起動強度、故障の隔離。 | BEAM/actor runtime、全サービスをアクターにする。 |
| **Genode/NixOS** | 宣言的な構成、再現可能な image、小さい trusted base。 | フル component framework、Nix 言語、今の完全な再現性。 |
| **seL4** | カーネルを小さな mechanism に保つ規律。 | 形式検証、capability ABI、今のマイクロカーネル純粋性。 |
| **Oberon** | 一人が全体を読めること、単純なインターフェース、全体の見通し。 | Oberon 言語、GC、独特の module システム。 |

## 6. 主要決定（決定ログ）

| 決定 | 日付/フェーズ | 却下した代替 | 理由 | 再検討条件 |
|---|---|---|---|---|
| 現行 ABI を維持し、capability/handle/namespace への全面書き換えをしない。既存の番号は意味を変えず、追加は新しい番号で行う。 | 2026-12-10 / 基線 | handle/namespace/message への全面移行 | 単一ユーザの個人用。GUI/net/CUI が先。ABI は Linux 依存ではなく、既存 49 syscall (0–49、16 は予約)・61 ホストテスト・シェル・ジョブ制御の意味を守る方が軽量。 | 未信頼アプリを動かす、マルチユーザにする、GUI のサンドボックスが必要になる、fd/プロセスモデルが GUI/net を計測上塞ぐ、のいずれか。 |
| エディタは base image のアプリとし、コア/rt に入れない。 | 2026-12-10 / 基線 | カーネル内蔵エディタ、rt 内蔵エディタ | 差し替え可能、故障隔離、manifest で管理できる。エディタは特権を必要としない。 | エディタが特権機能を要求する場合 (想定しない)。 |
| コンポジタはユーザ空間サービスとし、GUI ポリシーをカーネルに置かない。 | 2026-12-10 / 基線 | カーネル内コンポジタ、カーネル内フォーカス/配置 | ポリシーをカーネル外に保ち、差し替え/再起動を可能にする。TCG でも damage 描画で軽量にできる見込み。 | ユーザ空間で性能が出ず、kernel assist が必要になった場合。ただしポリシーは移さない。 |
| GUI ターミナル用に pty を P10 で追加する。 | 2026-12-10 / P10 | パイプのみ、カーネルコンソールのみ | 既存 shell の termios/ジョブ制御/シグナルをそのまま使うには疑似端末が要る。端末ごとのサイズも持てる。 | pty なしで terminal emulator がジョブ制御を満たせる場合 (想定しない)。 |
| FAT write を維持し、object store を今作らない。クラッシュ整合性はアプリの temp+rename 保存とホスト fsck 検査で運用する。 | 2026-12-10 / 基線 | native log store、FAT read-only、FAT rename の journal 化 | ホストとの交換と日常データに FAT write が必要。既にテスト済み。FAT の `rename` はジャーナルされないため、kernel の atomicity は主張せず、保存を temp+rename の all-or-nothing にする。object store は書き換えであり、GUI/net を遅らせる。 | 構造破壊/データ損失/容量/名前で日常利用が破綻したとき。その場合も小さな journaled store に限定する。 |
| TCP は P13 で STREAM socket ABI の裏に追加する。 | 2026-12-10 / P13 | TCP を今作る、UDP only を続ける、ユーザ空間 TCP を先に作る | アプリの ABI を変えない。UDP/virtio の投資を保つ。TCP の状態機械とテストを独立に育てる。 | 外部ネットワークが最優先になったとき。P13 を前倒しする。 |
| rt は静的とし、共有 libc/動的リンクを持たない。 | 2026-12-10 / 基線 | libc、共有ライブラリ、動的リンカ | no libc の制約、決定性、小メモリ、単純ブート。 | アプリのサイズ/再ビルドコストが支配的になったとき。それでも静的リンクを先に検討する。 |
| ドライバはまずカーネルに置き、後でインターフェースの裏でユーザ空間へ移せるようにする。 | 2026-12-10 / 基線 | 今すぐユーザ空間ドライバ、マイクロカーネル | 現行 AHCI/virtio/PS2 が動いている。DMA/IRQ grant の risk を後回しにし、GUI/net を優先する。 | ドライバ故障の隔離やハードウェア拡張が必要になったとき。ABI を変えずに移す。 |
| base image を `image/manifest` で宣言する。 | 2026-12-10 / P8 | build.sh の暗黙ファイル列挙、手作業 image | 差し替え可能性 (成功条件 d)、manifest と image の内容一致、アプリ/サービスの境界を明確にする。完全な bit-for-bit 再現性は目標にしない。 | manifest が複雑化しすぎたとき。宣言性は保つ。 |
| プロセス上限は P11 で 16 に上げる。32 は必要時のみ。 | 2026-12-10 / P11 | 8 のまま、いきなり 32 | GUI で compositor/terminal/shell/editor/netd が同時に必要。16 なら kernel stack は 16 × 32 KiB = 512 KiB。 | 16 で足りない、またはメモリ予算を超える場合。32 は +512 KiB を測ってから。 |

## 7. ロードマップ P8–P14

基準は current `main`。各フェーズは前フェーズの品質ゲートを満たしてから開始する。CUI を先にし、GUI は継ぎ目の後、ネットは最後に置く。

| Phase | 主題 | Demo | Serial / host assertion | メモリ予算 | やらないこと |
|---|---|---|---|---|---|
| **P8 CUI I** | エディタ (vi 風、64 KiB、VT/winsize 使用、保存は in-place で P9 まで atomic でない)、pager、`mv`（copy+unlink、非原子的）、`cp -r`、`rm -r`、`head/tail/sort`、shell の引用/glob/変数/`&&`/`;`、履歴、winsize、fd 64、jobs 16、base image manifest | 5 日間の dogfood。ノート編集、README 閲覧、ファイル整理、ジョブ操作。 | `edit: saved N`、`pager: ok`、`shell: glob/quote ok`、`winsize`、`mv: copy+unlink ok`、`meminfo ≤8 MiB (frames)`、`manifest: 内容一致/レイアウト決定`。 | ユーザバッファ ≤128 KiB、fd/jobs の増分 ≤8 KiB。CUI frames ≤8 MiB。 | GUI、net、procs>8、pty、TCP、temp+rename の all-or-nothing 保存 (P9)。 |
| **P9 CUI II** | `sync`、`rename`（FAT のディレクトリエントリ書き換え。ジャーナルなし）、アプリの all-or-nothing 保存（TMP/BAK+rename）、クラッシュ整合性、故障注入、recovery sweep、ホスト交換、時刻設定、設定ファイル | 保存中に QEMU を kill → 生 image は `*.TMP`/`*.BAK` や cross-link/lost-chain window を含みうる → 再起動して editor の recovery sweep → 対象ファイルは旧版か新版（混在しない）→ 回復後のホスト `fsck.fat -n` は構造破壊なし（許容: FSInfo hint、文書化した `unresolved`）。ホストとファイル交換。`date -s` と config。 | `rename: not journaled`、`crash: save: temp-write/rename/renamed/old-or-new`、`fsck: no structural (after recovery; host)`、`time: set`、`config: ok`、`meminfo ≤8 MiB (frames)`。 | 追加 ≤64 KiB。CUI frames ≤8 MiB。 | GUI、net、TCP。 |
| **P10 継ぎ目** | `shm`、`fb_info/map`、`input` + PS/2 マウス、`wait_any`（複数待ち。既存 `SYS_WAIT=10` とは別）、`pty`、STREAM socket の土台 | `fbtest` が矩形を描く。`inputtest` が座標を出す。`waitt` が入力/ソケット/子/timeout を `wait_any` で待つ。`sock: stream ok`。pty で shell。 | `fb: 1280x800`、`input: mouse`、`wait_any: ok`、`pty: ok`、`sock: stream ok`。 | カーネル +≤64 KiB、イベントリング 2 KiB、pty 2 ペア ~10.5 KiB (`.data`; P11 の 2 端末用)、shm テスト 1 MiB 境界 (ユーザ)。CUI frames ≤8 MiB。 | compositor、DHCP/DNS、TCP。 |
| **P11 GUI** | compositor、shm サーフェス、damage、pty ターミナル、タイリング、フォーカス、procs 16 | GUI で shell/エディタ。2 枚のタイル端末。クリックでフォーカス。 | `gfx: up`、`surface 640x400 ×2`、`damage N`、`focus term1`、`term: ready`、`procs: 16`、`meminfo ≤16 MiB (frames; fb 別)`、`fb: 1280x800 4096000 bytes`。 | サーフェス 2.0 MiB (640×400×4 ×2)、ユーザスタックは 1 プロセス 8 KiB (2 ページ) + 需要成長、16 カーネルスタック = 16 × 32 KiB = 512 KiB。実測 used frames 約 1,710 (≤16 MiB; fb は 4,096,000 B 別)。 | ツールキット、GPU、アニメーション、重なりウィンドウ、クリップボード、X11/Wayland。 |
| **P12 net** | netd、DHCP、DNS、外部 UDP、broadcast、ソケット 8→16 | DHCP で IP、DNS 解決、ホストと UDP echo。 | `netd: dhcp`、`dns: ok`、`udp: echo`、`wait_any: sock`。 | +≤256 KiB (ソケット 8→16 で +約94 KiB、netd/DNS)。frames の増分 ≤1 MiB。 | TCP、TLS、IPv6、実機 NIC の網羅。 |
| **P13 TCP** | STREAM ソケット、再送/ウィンドウ、ホストプロキシ | ホストへ TCP echo、小さな HTTP GET (`curl`)。 | `tcp: connect`、`tcp: echo`、`tcp: close`、`host: tcp ok`、`host: http ok`。 | +≤512 KiB (16 ストリーム)。frames の net 増分 ≤1 MiB。 | TLS、HTTP サーバ、IPv6、ゼロコピー、ユーザ空間 TCP。 |
| **P14 堅牢化** | 電源断、バックアップ、性能、予算固定、1 週間運用 | GUI+net+CUI で 1 週間。保存中に電源断 → 再起動 → 対象ファイルが旧版か新版のどちらか。ホストの `fsck.fat -n` は構造破壊なし（許容: FSInfo hint、`*.tmp` の残骸）。 | `meminfo` 予算 (frames)、`save: old-or-new`、`fsck: no structural (host)`、`gfx: fps`、`procs: 16`、全シャード `OK`。 | 増やさない。frames ≤17 MiB; fb は別。 | capability 全面書き換え、マルチユーザ、32 procs (必要時のみ)、X11/Wayland。 |

- **P8.0 (端末能力)**: コンソールに VT100/ANSI の最小部分集合 (CUP/ED/EL/SGR 反転/DECTCEM/CR、分割シーケンス対応) と `TIOCGWINSZ` を追加する。全画面アプリ (エディタ、pager) はこの端末能力に依存する。
- **P8.3 (シェル言語と base image)**: fd を 64、shell のジョブ表を 16 にし、引用・`$NAME`/`${NAME}`/`$?`・`;`/`&&`/`||`・glob・32 行履歴を追加する。FAT の base image は `image/manifest` の class/name/source/順序だけから作り、host staging も source 列から導出し、app を差し替えても kernel class の image バイトが変わらないことをホストで検査する。シェル変数は子へ export しない (exec に env がない)。
- **P10.0 (fb_info と input の一部)**: 共有フレームバッファは全ユーザアドレス空間に 1:1 の USER read/write (`PCD`, `DEV_NOFREE`) でマップし、`SYS_FB_INFO` が stride/width/height/shift を返す。カーネルコンソールは SMAP 下で `cpu::with_user_access` により RFLAGS.AC を立てて描画する。`SYS_INPUT` は 2 KiB のイベントリング (128 件) から `InputEvent` (16 バイト) を最大 64 件コピーし、空なら `Wait::Input` でブロックする (`INPUT_NONBLOCK` で 0)。IRQ12 (`VEC_MOUSE` 44) は 8042 の AUX ビット (bit5) を確認して PS/2 マウスの 3 バイトパケットだけを読み、dx/dy (y は下向き正) とボタンを push する。`fbtest` と `inputtest` を kern シャードで warm-up + measured の 2 回検査する。P10 の残り (`wait_any`、`shm`、`pty`、STREAM の土台) は P10.1/P11.0 で実装済み。
- **P10.1 (wait_any / shm / pty / STREAM の土台)**: `SYS_WAIT_ANY` 52 は最大 8 件の `WaitSpec` (子/パイプ読み端/UDP/TCP ストリーム・リスナー/入力イベント) を `copy_from_user` で検証し、準備完了の最小インデックスを返す。何も消費せず、timeout 0 は -2、`u64::MAX` は無限、それ以外は 10 ms tick の期限で `Wait::Any` にブロックし、期限は再実行で延びない。ブロック状態は `Process` の静的フィールドに置き、子の終了/停止/再開、パイプ、UDP/TCP、入力、タイマのウェイク経路が BKL 下で状態を反転するだけ (割り当て・ロックなし)。`SYS_SHM_OPEN` 53 は 1..=31 バイト UTF-8 名、最大 8 オブジェクト、プロセスごと 4 ハンドル (id はハンドル枠)、`SHM_CREATE` は P11 で 256 ページ (1 MiB、640x400x4 のサーフェス用) までゼロ初期化フレームを確保する。`SYS_SHM_MAP` 54 は mmap 窓に RW VMA を作って全ページを即時共有マップ (`frames::share` + `map_user`、`PTE_SHARED` ビット 10) し、失敗は全ロールバック。`SYS_SHM_CLOSE` 55 は最後のハンドルで名前とベース参照を解放し、既存マッピングは共有参照で有効なまま。`fork` はハンドルを共有し (`exec`/終了で閉じる)、マップ済み shm ページは通常ページ同様 CoW で分離される (プロセス間共有は `shm_open` + `shm_map`)。`SYS_PTY_OPEN` 56 は P11 でシステム全体 2 ペアに拡張 (各ペアは両方向 2 KiB リングと独立 `Tty` (termios/editor/fg_pgrp/owner_sid/job_control、既定 80x24)、両端クローズ後に再利用可)。master→slave 入力は slave の cooked/raw 規律を通り ECHO を master 出力へ返す。ISIG の 0x03/0x1a は pty 前景グループへ SIGINT/SIGTSTP を送って editor と入力を破棄する。`Process.ctty` はコンソール/pty を区別し、tcsetpgrp/tcgetpgrp/ioctl と `SPAWN_PGID_NEW_FG`、セッションリーダ終了/TIOCNOTTY の SIGHUP が両方の tty に効く; `sh.elf` は pty slave 上で外部コマンドを前景ジョブとして実行できる。`SOCK_STREAM` は P13 で最小 TCP として実装済み (下記 P13.0)。`waitt`/`shmt`/`ptyt`/`sockt` を kern と sh の両シャードで検査し、`ptyt` は 2 ペア/3 つ目の拒否、ISIG Ctrl-C、pty 上の shell も含む。
- P10 の限界: `/dev/tty` はコンソール限定のまま (pty を制御端末にしたプロセスは slave fd を直接使う)。pty は 2 ペアまでで、`TIOCGWINSZ` は 80x24 固定 (TIOCSWINSZ なし)、master を閉じても SIGHUP を自動生成しない (slave read は EOF 0)。shm は 8 オブジェクト・4 ハンドル、`fork` は既存マッピングを CoW 分離する。shm_open は名前空間が単一でサイズ/権限/名前変更の ABI はない。STREAM ソケットは P13 で実装済み。
- **P11.0 (16 procs / 2 pty pairs / GUI)**: `MAX_PROCS` を 16 にし、カーネルスタックは 16 x 32 KiB (1 スロット 0x20000 ストライド、最下位 `0xfffffffffee18000`、既存 2 MiB PT 範囲内) を共有 PML4[511] に置く。`Process.ctty` は `Option<TtyKind>` (`TtyKind::Pty(u8)` で 2 ペアを区別) とし、ペア最終クローズで該当 ctty を落とす。ユーザ空間の `comp.elf` (manifest service) が `term1`/`term2` の 640x400 32bpp shm サーフェス (各 1,024,000 B = 250 ページ) と `ctl` 1 ページを作成し、1280x800 fb の `(0,0)`/`(640,0)` にタイル表示する。`term.elf` は `pty_open` + `setsid` + `TIOCSCTTY` で pty slave を制御端末にして `sh.elf` を走らせ、8x8 フォント (font8x8) の 80x49 グリッド + 8px フォーカスバー領域へ描画する。キー転送ヘルパは shm map 前に fork し (fork の CoW が共有ページを壊さない)、pty 出力を描画して damage rect を seq 付きで出版する。compositor は `SYS_INPUT` (Enter/Backspace を含む PS/2 キー) とマウスを読み、左クリックでフォーカスを切り替えて上部バーを再描画し、damage rect を fb に blit する (seq が飛んだらそのタイルを全画面 blit)。GUI 中はコンソール入力を raw (VMIN=0/VTIME=0) で drain し、終了時に termios を復元する。テストは kern シャードで `proct` (16 スロット、`procs: 16`) と GUI (`hello` を term1、クリック後 `echo term2-ok`、`exit` で終了) を warm-up/measured で実行し、`gfx: up`/`fb: 1280x800 4096000 bytes`/`surface 640x400 ×2`/`focus term1`/`focus term2`/`term: ready`/`damage N` と meminfo の free frames 一致 (used 1850 frames、16 MiB=4096 frames 以内; `test.sh` は全 frames 行の used ≤4096 を検査) を検査する。
- P11 の限界: GUI は 2 枚の固定 640x400 サーフェスを上部に左右タイルするだけで、重なりウィンドウ・ウィンドウマネージャ・クリップボード・GPU アクセラレーション・アニメーションはない。描画は 8x8 ASCII フォントのみで、VT は CR/LF/BS/TAB、CUP、ED2、EL、DECTCEM、SGR 無視のサブセット (色・スクロール領域・全角・その他の CSI なし)。term は自動テスト用に pty 出力をシリアルコンソールへ行単位でミラーする。フォーカスはマウスのみ。GUI 端末 (compositor/term) では Ctrl-C/Ctrl-Z が pty に届かない — keyboard.rs の ctrl_c()/ctrl_z() はコンソール ring にだけ push し SYS_INPUT イベントを生成しないため、console termios を lflag=0 にして console ring を読む compositor は Ctrl-C/Ctrl-Z を捨てる (既知の制限・将来 follow-up・テスト未カバー)。GUI が異常終了 (SIGKILL 等) するとコンソール termios が raw のまま残る可能性がある (通常終了では復元)。pty の `TIOCGWINSZ` は 80x24 固定のまま。shm の fork CoW 制約、単一名前空間は継続する。P13 TCP は下記で実装済み。
- **P12.0 (16 UDP sockets / broadcast / netd)**: `MAX_SOCKETS` を 16 にした (静的 NET テーブル約 191 KiB; 初期化子は全 0 で `.bss` に置き、既定 IP 10.0.2.15/24・gateway 10.0.2.2 は `net::init` で実行時設定)。`SYS_NET_CONFIG` 57 は addr/netmask/gateway のスカラ u32 を検証して設定する (全 0 = 未設定、それ以外は連続 /30 以上のマスク・サブネット内ホスト・gateway 0 または同一サブネット; 変更時に ARP キャッシュと待機パケットを破棄; 不正引数は -1 で旧設定維持)。UDP 送信は 255.255.255.255 と設定サブネットのブロードキャストを ARP なしで Ethernet ff:ff:ff:ff:ff:ff に送り、同じポートのローカルソケットへも配送する (NIC なしはローカル配送のみ)。受信は自 IP と両ブロードキャストをポート別キューへ届け、未設定時はブロードキャストのみ受け付ける (DHCP は BOOTP broadcast flag を使う)。netd (`user/src/bin/netd.rs`, service) は `dhcp` (実 DISCOVER/OFFER/REQUEST/ACK、yiaddr/option 1/3/6/54 解析、`SYS_NET_CONFIG` 設定、`netd: dhcp ...` マーカー)、`dns <server_ip> <port> <name>` (A クエリ送信と応答解析、`dns: ok <ip>`)、`wait_any` (`SYS_WAIT_ANY` のソケット timeout/ready) を持ち、net シャードの warm-up/measured で fake host DNS responder (`scripts/udp_host.py dns`) と実 DHCP を検査する。`udpecho <port> <count>` は処理後に `udp: echo` を出す。フレーム参照カウント表は `u8` (1 フレーム 1 バイト、飽和 255、512 MiB で 32 フレーム) に縮小し、ソケット 16 個の +約 95 KiB を上回る 128 KiB を節約して net シャードの used は基準 1848→1840 frames に減った。
- P12 の限界: TLS/IPv6/フラグメント再構成/ICMP は未実装 (P14 以降)。DNS は A レコードのみで、名前解決ポリシは netd の明示引数 (cache/config ファイルなし)。DHCP は DISCOVER/OFFER/REQUEST/ACK の 1 回交換のみ (renew/T1/T2、NAK 再試行、複数 interface なし)。netd は MAC 取得 ABI がないため固定の合成クライアント HW アドレス/client-id を DHCP の chaddr に使う (lease/IP/option は実応答から解析; 実機 NIC での MAC 一致は未検証)。NIC なし (`NET=0`) ではブロードキャストはローカル配送のみ。ARP retry/timeout、TX ring 満杯、ワイヤからの queue-full ドロップ、malformed frame、実機 NIC は未検証。P13 TCP は下記で実装済み。
- **メモリ削減パス (P12 後)**: boot loader は ELF ヘッダ/プログラムヘッダを小さなスタックバッファで読み、PT_LOAD を 16 KiB チャンクで UEFI ファイルから直接カーネルフレームへコピーする (W^X 検証・配置は不変; kernel.elf 全読み `Vec` 廃止で -91 frames)。`BOOTINFO_PAGES` 16→4 (-12; `BootInfo` + memmap が収まることを loader が検査)、`BOOT_STACK_SIZE` 64→16 ページ/64 KiB (-48)、boot CPU の #DF スタックは `process::init` の `DF_STACK_TOP` のみで `percpu::setup_stacks(0)` は idle スタックだけを map (-4)、AHCI IDENTIFY フレームを使用後 `free_frame` (-1)、FAT `BOUNCE_MAX_FRAMES` 32→16 (64 KiB/128 セクタ; boot log も 128 セクタ; -16)、shm `[u32; 256]` (-8 KiB) と tmpfs `[u32; 64]` (-4 KiB; 合計 -3 frames)。合計 -175 frames/700 KiB で、使用 frame は boot/kern/sh/fs/net = 1665/1667/1670/1671/1665。ユーザスタックは初期 2 ページ (8 KiB) に減らし (live process あたり 24 KiB 節約)、64 ページの需要成長窓はページを飛ばす順不同のフォルトもゼロ埋めページを割り当てる (シグナルフレームの `ensure_stack_pages` も同じ窓を用意)。boot stack 64 KiB と 2 ページ user stack は全 5 シャード + p9_crash + host fsck と NET=0/SMP=1 sanity で検証済み。限界: 将来 boot stack をさらに縮める場合は再検証必須。`BOOTINFO_PAGES` 4 ページの memmap 容量 (~400 entries) を超える環境では切り捨てられる (現 QEMU は 112 entries)。フレーム番号 `u32` は 512 MiB 以下の物理メモリを前提とする。P13 で TCP を追加した (上記 P13.0)。
- **P9.0 (rename/sync と atomic save)**: FAT のファイル rename は同一ディレクトリのファイルだけを対象にし、旧名と target の全 LFN/short エントリが同一 512 バイトセクタにある場合はその 1 セクタを書き換えて新名の作成と旧名の削除 (replace では target の更新) を同時に行う same-sector fast path とする。セクタをまたぐ場合は新名を作成・FLUSH してから旧名を削除する slow path を使い、その共有チェーンの window は editor の recovery sweep が解消する。ジャーナルは持たない。失敗でクラスタを解放しない。open node は移動先へ追随し、mount 越え・dir・cross-directory は拒否する。tmpfs も editor 用に in-memory rename を持つ。`SYS_SYNC` は dirty node、FAT 全コピー/FSInfo、AHCI FLUSH CACHE を順に確定する。editor の保存は target の 8.3 alias `FILE.TMP` を write → close/commit → `sync` し、`FILE` があれば `FILE`→`FILE.BAK`、`FILE.TMP`→`FILE`、`FILE.BAK` unlink の順に行う。各 rename は同一セクタの fast path だけを通し、失敗時は可能な限り temp を消してバッファを保持する。
- **P13.0 (最小 TCP STREAM)**: `MAX_TCP_CONNS`=16 (各 TCB は 4 KiB RX + 4 KiB TX リング、メタデータ込みで静的 `TCP` テーブル 132,032 B `.bss`、`zeroed()` で padding もゼロ)、`MAX_TCP_LISTENERS`=4 (backlog 1..=8、accept キュー 8)、`SYS_SOCKET` 34 の `SOCK_STREAM` と `SYS_CONNECT` 58 / `SYS_LISTEN` 59 / `SYS_ACCEPT` 60、`Wait::TcpConnect/TcpAccept/TcpRead/TcpWrite` と `WAIT_ANY_SOCKET` 対応。MSS 1460 広告/peer MSS 解析のみ (window scale/SACK/timestamps なし)、順序外・重複は破棄して ACK、ストップアンドウェイト (peer MSS/window/1460 の最小)、RTO 300 ms の指数バックオフ (初回+3 再送、約 4.5 秒で失敗)、決定的 ISN、TIME_WAIT 750 ms、FIN_WAIT_2 10 秒上限。`bind` は UDP と独立な TCP ポート空間 (TIME_WAIT 含む)、connect のエフェメラルは 49152.. で全ローカル TCP ポートを回避、listener は TCB を消費せず 16 接続+1 listener が可能。RST は未知ポート/closed に送り RST には返さない。FIN/RST は read/write/connect/accept と Wait::Any を起動し、EOF は 0、エラー/未接続/listener は -1。TCP は IPv4 のみでループバック/自己接続なし。
- **P13.1 (HTTP クライアント `curl.elf`)**: `user/src/bin/curl.rs` (manifest `app CURL.ELF`) が `curl [options] URL` を提供する。URL は `http://host[:port][/path[?query]]` (裸の `host[:port][/path]` も `http://` 扱い、`#fragment` は除去)、IPv4 リテラルまたはホスト名。`https://` は `curl: https not supported (no TLS)` で終了コード 1、その他のスキームはエラー。オプションは `-o FILE` (本文を `O_WRONLY|O_CREAT|O_TRUNC` でファイルへ)、`-i` (ステータス行+ヘッダを出力)、`-I` (HEAD、ヘッダのみ)、`-L` (301/302/303/307/308 を最大 5 回、絶対 `http://...` とルート相対 `/...` の Location のみ、`https` へのリダイレクトは TLS エラー)、`-n SERVER` (`ip` または `ip:port`、既定ポート 53)、`-s` (エラー診断を抑止)、`-h`/`--help`。終了コードはレスポンスを処理すれば 0 (404 を含む)、DNS/TCP/HTTP 解析/未対応スキーム/リダイレクト超過は 1、使い方エラーは 2。DNS はホストが IPv4 リテラルなら省略し、それ以外は UDP ソケットで実 DNS A クエリを送る: ID 一致・QR・RCODE を確認し、question をスキップ、answer を走査して CNAME を読み飛ばし最初の A レコードの 4 バイト IPv4 を返す (名前の圧縮ポインタは境界付きでスキップ)。1 秒の `wait_any` タイムアウトで最大 3 回送信し、UDP fd は全経路で閉じる。ネームサーバは `-n` が最優先、次に `/tmp/net.cfg` の `dns <ipv4> [port]` 行 (`netd dhcp` が書く)、どちらもなければ QEMU slirp 既定の `10.0.2.3:53` にフォールバックする (カーネル既定 IP 10.0.2.15/24・gw 10.0.2.2 と同じ slirp 環境) ので、QEMU 起動直後でも `netd dhcp` なしでホスト名 HTTP が動く。DNS 応答がなければ `curl: dns failed` で終了コード 1。TCP は `SOCK_STREAM` で接続し、HTTP/1.1 の GET/HEAD リクエスト (`Host: host[:port]`、`User-Agent: basalt-curl/1.0`、`Accept: */*`、`Connection: close`、CRLF) を送る。レスポンスはステータス行 + ヘッダ (名前は大文字小文字を区別せず、行長 512 バイト・ヘッダ 64 個・ヘッダブロック 2 KiB で制限)、`Transfer-Encoding: chunked` (16 進サイズ + `;ext`、CRLF、データ、0 チャンク + トレーラ)、`Content-Length` 厳密読み、長さなしは EOF までを扱い、HEAD/204/304 は本文なし。本文は 1 KiB バッファでストリームし全体を読み込まない。`netd dhcp` は成功時に `/tmp/net.cfg` へ `ip <ip>` / `gw <gw>` / `dns <ip>` (option 6 がある場合のみ) を書き、失敗しても DHCP は成功のまま `netd: dhcp warn: /tmp/net.cfg` を出す。テストは `scripts/http_host.py serve PORT EXPECT SECS HOST` (固定エンドポイント、1 セッション 19 リクエスト、`host: http ok`) と `scripts/udp_host.py dns ... [ANSWER_IP [COUNT]]` (`fake.test` -> 10.0.2.2、COUNT=2) を net シャードの warm-up + measured の両方で動かし、`net.cfg` の内容、IP リテラル/ホスト名 (-n と net.cfg 経由)、`-i`/`-I`/`-o`、32 KiB `/big` の `wc` (`512 512 32768 /tmp/h.bin`)、chunked、リダイレクト成功/ループ/HTTPS エラー、404、接続拒否、未対応スキーム、使い方エラー、`-s` を検査する。`/tmp` の一時ファイルと `/tmp/net.cfg` はテスト終了時に削除し frames の一致を保つ (curl 追加による frames 増加なし、net = 1703)。
- P13.1 の限界: HTTP/1.1 の平文のみで、HTTPS/TLS は未実装 (明示エラー)。POST/PUT などのボディ送信、Cookie、認証、プロキシ、keep-alive/パイプライン、HTTP/2、相対リダイレクト (ルート相対 `/...` と絶対 `http://...` のみ)、IPv6、DNS の A 以外 (AAAA/CNAME 解決) は未対応。テストは QEMU slirp の 10.0.2.2 とローカル fake DNS/HTTP のみで、既定 DNS 10.0.2.3 経由の外部インターネット (起動直後から `netd dhcp` なしで動作) は手動確認の範囲。`NET=0` では curl テストをスキップする。
- P13 の限界: IPv4 のみ、ループバック/自己接続なし、IPv6/ICMP/TLS なし。TCP オプションは MSS のみ (window scale/SACK/timestamps/keepalive なし)、順序外再構成なし、データは stop-and-wait で同時に 1 セグメントのみ (TX リングは 4 KiB でバッファは可能)、再送は最大 3 回 (約 4.5 秒)、TIME_WAIT 750 ms、FIN_WAIT_2 10 秒上限、SO_REUSEADDR なし。テストは QEMU slirp の 10.0.2.2 と hostfwd 経由のみで、実機 NIC・外部インターネット・パケットロス/再順序・フラグメント・malformed 大量注入は未検証。`NET=0` では TCP テストをスキップする。
- **P9.2 (recovery sweep)**: editor 起動時に対象ディレクトリの `FILE.TMP`/`FILE.BAK` を調べ、`FILE` あり + TMP は FILE を残して TMP を削除、`FILE` なし + TMP は TMP→FILE (新版)、`FILE.BAK` + `FILE` は BAK を削除、`FILE.BAK` + `FILE` なし + TMP なしは BAK→FILE (旧版) とする。同じ内容の重複名 (crash の create/delete window が同じチェーンを 2 名で参照) は rename replace で survivor のチェーンを解放せずに重複名を消す。rename/unlink の失敗、lost chain、曖昧さでは `recovery: unresolved <path>` を出してファイルを残し、ループ・停止しない (root `SAVE.HOLD` 時だけ serial マーカー、通常は `edit: <path>: recovery unresolved`)。
- **P9.1 (time/config)**: `SYS_SETTIME` は CMOS RTC を UTC で設定し (2000–2099、SET bit、BCD/12h/24h を保存; 任意プロセス)、`date -s <unix>` から読める。`CONFIG.TXT` は sh 起動時に読む 1 行 1 個の `NAME=value` (literal、export なし) とし、manifest の data で配布する。
- P9 の未実装/限界: FAT のディレクトリ rename・cross-directory move は未対応。rename は同一セクタを one-write fast path、またぐ場合を create/delete slow path とし、セクタ書き込みの原子性と共有チェーン window に依存する (ジャーナルなし)。`scripts/p9_crash.py` は editor の保存 4 点 (temp-write/rename/renamed/old-or-new) で QEMU を kill し、生 image の fsck を記録して再起動・recovery sweep 後の旧版/新版と fsck を検査する決定的な故障注入であり、rename の途中状態や実際の電源断を再現するものではない。生 image の `*.TMP`/`*.BAK` と cross-link/lost-chain window は許容し、回復後の構造破壊だけを失敗にする。`build/p9-crash.log` と `build/p9-crash/` のケース別 raw/final image・serial・fsck-raw/fsck-after-recovery を証跡として残す。`save: renamed` の raw window は共有チェーン (cross-link) を作り、recovery が survivor のチェーンを解放しないことも検査する。通常使用の fsck は clean を要求し、P8 の 5 日 dogfood は未達のまま (P10/P11 の機能ゲートは実装済み)。
- P8 の 5 日 dogfood が失敗したら P10 に進まない。エディタ/pager/shell の摩擦を直す。
- P9/P14 の `fsck: no structural` は serial ではなく、QEMU 終了後にホストで `fsck.fat -n` を実行するホスト検査である。クラッシュ後は対象ファイルが旧版か新版のどちらかで、cross-link/lost chain/directory corruption がないことを要求する。通常使用 (クラッシュなし) は完全 clean を要求する。ゲストに fsck コマンドは要求しない。
- P11 の GUI は 1280×800 (fb 4,096,000 B) を既定とする。fb は別枠とし、frames は同じ予算に収める。
- P12/P13 のネットは、可能なら P11 の GUI と独立にテストできるよう、netd をコマンドラインからも起動できるようにする。

## 8. 品質ゲート

コミット/マージは次をすべて満たす。

- **lint**: `scripts/lint.sh` が通る (`cargo fmt --all --check` と全クレートの clippy `-D warnings`)。
- **host tests**: `scripts/unit.sh` が通る。現在は 72 テスト。純粋ロジックは `kcore` に置き、ホストで検査する。
- **5 シャード**: `scripts/test.sh` の `boot/kern/sh/fs/net` がすべて `test: OK`。TCG で決定的に通る。
- **frames**: 各シャードの `frames:` 行の free 数がリークなく一致する。クラッシュ/例外は文書化されたトリガ以外で出さない。
- **CI**: `.github/workflows/ci.yml` が lint → unit → test の順で通る。
- **メモリ**: `meminfo` の frames を各フェーズで測定する。frames は CUI ≤8 MiB、GUI ≤16 MiB、net +≤1 MiB (frames 総計 ≤17 MiB) を検査する。fb は P10 以降に `fb_info` の stride×height から計算し、1024×768 ≤3 MiB、1280×800 ≤4 MiB を別枠で検査する。超過は失敗にする。
- **ホスト fsck**: 通常使用 (クラッシュなし) は `fsck.fat -n` が完全に clean であることを要求する。P9/P14 の故障注入/電源断は、kill 直後の raw image の fsck を記録し (TMP/BAK と cross-link/lost-chain window は許容)、再起動して recovery sweep を実行した後の fsck が cross-link・lost chain・directory corruption なしであることを要求する。回復不能な `recovery: unresolved` は文書化したケースだけ許容する。FSInfo hint (`Free cluster summary uninitialized` など) は許容する。ゲストに fsck コマンドは要求しない。
- **文書**: 振る舞いを変えたコミットは `README.md`、`AGENTS.md`、この文書を同じコミットで更新する。設計判断は決定ログに残す。
- **弱体化の禁止**: テストの削除、スキップ、条件緩和で通さない。意図的な仕様変更はテストと文書を同時に更新し、決定ログに理由を残す。
- **ハードウェア経路のテスト専用コマンド禁止**: ハードウェア経路のためにカーネルシェルへテスト専用コマンドを追加しない。既存コマンド、serial、ホスト側の検査で確認する。既存の `crash panic`/`crash fault` は `test.sh` が使う文書化済みの例外とする。新しい例外はこの文書と `test.sh` を同時に更新する。
- **決定性**: ゲストに乱数やホスト時計を持ち込まない。boot シャードの `sleep`/`uptime` だけを文書化された例外とする。

## 9. この文書の変更手順

1. 変更を提案し、影響する原則 (第 3 節) と決定 (第 6 節) を明示する。
2. コードと同じコミットでこの文書を更新する。コードより先に原則を変える必要がある場合は、文書を先に更新する。
3. 第 6 節の決定ログに、日付/フェーズ、却下した代替、理由、再検討条件を追加する。
4. `README.md` の機能、`AGENTS.md` の不変条件に影響する場合は、同じコミットで更新する。
5. 品質ゲート (第 8 節) を追加/変更する場合は、テストと serial 検査も同じコミットで追加する。
6. チャットや設計議論は、この文書に着地するまで規範ではない。コードとこの文書が矛盾したら、この文書が正であり、コードを直すか、この文書を明示的に改訂する。黙ってコードに合わせない。

## 10. 用語

| 用語 | 意味 |
|---|---|
| **rt** | 各アプリに静的リンクする no_std ランタイム。syscall ラッパー、アロケータ、argv、I/O を持つ。現行 `ulib` を発展させる。 |
| **ABI** | `common` にある syscall 番号/型。独立した層ではなく、app/rt と kernel の境界。 |
| **handle** | この文書では fd や shm の参照を指す総称。現行 ABI は fd 0–63、socket fd が内部で指す socket table index、shm のプロセスあたりハンドル id 0–3 (オブジェクト表 index+1 を保持) を持つ。統一オブジェクト ID や capability モデルではない。 |
| **service** | ユーザ空間で動く常駐プロセス。compositor、netd、pty、supervisor。 |
| **app** | ユーザ空間のプログラム。shell、editor、pager、ファイルツール、ターミナルエミュレータ。 |
| **surface** | shm 上に置くクライアント所有のピクセルバッファ (P11)。 |
| **damage** | サーフェスの更新矩形リスト。コンポジタは damage だけを fb に反映する。 |
| **manifest** | base image の内容を宣言するリスト。`image/manifest` を build の入力にする (P8)。 |
| **rename / save** | FAT の `rename` はディレクトリエントリの書き換えで、ジャーナルされず crash-atomic ではない。アプリの保存は `FILE.TMP`/`FILE.BAK` と `sync`/close 後の same-sector rename を使い、クラッシュ後の editor 起動時に recovery sweep を実行して旧版か新版のどちらか (混在しない) を目標にする。raw image の `*.TMP`/`*.BAK` と cross-link/lost-chain window は許容する。 |
| **shm** | 複数プロセスで共有するメモリオブジェクト (P10)。 |
| **pty** | master/slave の疑似端末。GUI のターミナルエミュレータと shell の間に置く (P10)。 |
| **STREAM** | TCP 用の信頼性あるバイトストリーム socket 種別。P13 で最小実装済み。 |
| **wait_any** | 複数オブジェクトの準備完了を待つ新しい syscall。既存の `SYS_WAIT=10` (子の回収) とは別の番号を使う。 |
| **supervisor** | サービス/アプリの故障を検知し、再起動するサービス。 |
| **base image** | manifest から作る起動イメージ。アプリ/サービスを差し替えてもカーネルを再ビルドしない。 |
| **fs/socket interface** | カーネル内の VFS/UDP 実装をアプリから隠す境界。実装を後で移しても ABI を変えない。 |
| **kernel shell** | 開発/復旧用のフォールバック。通常の UI はユーザ空間 shell。 |
