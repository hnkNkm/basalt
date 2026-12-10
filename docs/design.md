# basalt 設計憲章

この文書は basalt の**規範**である。`README.md` は現在の機能と使い方、`AGENTS.md` は現在の実装と不変条件を説明する。現在の実装状態は `README.md`/`AGENTS.md` を正とし、将来の方向と規範はこの文書を正とする。設計判断が衝突した場合、この文書が優先する。規範は「〜する / 〜しない」で書き、例外は第 6 節の決定ログに残す。

## 1. 目的

basalt は、作者が日常のテキスト作業を Unix 風 CUI で行え、将来は自作 GUI と外部ネットワークへ拡張できる、軽量で決定的な個人用 OS である。

成功条件は次の 4 つとする。

- **(a) 5 日間の dogfood**: 連続 5 日、この OS だけをローカル作業 (ノート、README、ファイル管理、ジョブ) に使い、データ損失がゼロである。毎日の作業ログと、終了後の `fsck` 相当の検査で確認する。
- **(b) 5 シャード + ホストテスト**: `scripts/test.sh` の `boot/kern/sh/fs/net` がすべて通り、`scripts/unit.sh` が通り、同じ入力で同じ結果になる。`test: OK` と frames のリークなしを必須とする。
- **(c) メモリ予算**: 約 7 MiB の現状を基準に、CUI は 8 MiB 以下、GUI は 16 MiB 以下、net は GUI 後から 1 MiB 以下の増分に収める (総計 17 MiB 以下)。
- **(d) 差し替え可能性**: base image のアプリ/サービス (エディタ、コンポジタ、netd など) を別実装に差し替えても、カーネルを再ビルドせずに起動でき、同じテストが通る。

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
- TCP は P13 まで実装しない。TLS は当面実装しない。
- object store への移行、capability/handle/namespace への全面書き換えを現時点で行わない。再検討条件は決定ログに置く。

## 3. 設計原則

| # | 原則 | だからこう決める | チェック |
|---|---|---|---|
| 1 | **Unix は UI、基盤は独自** | コマンド名、argv、パイプ、リダイレクト、ジョブ制御は Unix 風に保つ。ABI と実装はこの OS の都合で決め、POSIX 互換のための syscall を追加しない。 | 新コマンドは文書化された ABI だけを使う。libc/POSIX ヘッダを持ち込まない。`test.sh` はコマンド意味論を検査し、POSIX 適合は検査しない。 |
| 2 | **mechanism と policy を分ける** | カーネルはフレーム、プロセス、最小 IPC、IRQ、shm、fb、tty、socket の機構を提供する。フォーカス、配置、DHCP/DNS、ジョブ編成はサービス/アプリが決める。 | カーネル差分にウィンドウ配置・フォーカス・DHCP の状態が入らない。入ったらレビューで拒否する。サービスを差し替えて同じ app test が通ることを確認する。 |
| 3 | **境界を先に引き、移動は後で** | fs/socket/display/input のインターフェースを先に定義する。実装は当面カーネル内にあってよい。後でユーザ空間へ移しても ABI を変えない。 | provider を差し替えて同じテストが通る。カーネル内実装と将来サービスが同じ ABI を使う。 |
| 4 | **アプリをコアに入れない** | shell、editor、pager、ファイルツール、ターミナルエミュレータは base image のアプリ。compositor、netd、pty、supervisor はサービス。カーネル/rt にリンクしない。 | manifest に列挙する。カーネル build にアプリコードがない。アプリを抜いたイメージでも起動して復旧 shell が出る。 |
| 5 | **base image はマニフェスト** | base image の内容は `image/manifest` で宣言する。build は manifest だけを入力にし、暗黙のファイル列挙をしない。P8 で導入する。 | manifest と image 内容が一致する。同じ manifest から同じ image hash になる。エディタを差し替えても kernel hash が変わらない。 |
| 6 | **no libc、静的 rt、安定 ABI** | rt は no_std の静的ランタイム。各アプリに静的リンクする。共有 libc、動的リンク、共有ライブラリを持たない。ABI はバージョン化し、追加は後方互換にする。 | バイナリに `DYNAMIC`/`INTERP` がない。`rt` 以外の共有ライブラリがない。ABI テストが通る。 |
| 7 | **軽量** | 静的テーブルを優先し、ページキャッシュを持たない。I/O ごと/フレームごとのヒープ確保をしない。予算を超える変更を入れない。 | `meminfo`/`gfxstats`/`netstats` の予算を検査する。アロケーションカウンタが 0 の経路を確認する。超過は失敗にする。 |
| 8 | **決定論的テスト** | 全ての振る舞いに serial 検査を持たせる。ホストテストは純粋ロジックに置く。5 シャード + host tests を必須ゲートにする。ゲストに乱数/ホスト時計を持ち込まない (boot シャードの文書化された sleep/uptime を除く)。 | `scripts/test.sh` の 5 シャードが `test: OK`。`scripts/unit.sh` が通る。frames の free 数がリークなく一致する。CI が同じ順で通る。 |
| 9 | **故障は隔離し、再起動する** | アプリ/サービスの故障でカーネルを panic させない。supervisor が再起動する。コンポジタが死んだらコンソールへ戻る。ユーザ空間の fault はそのプロセスだけを終了する。 | crash 注入で他プロセスとカーネルが生存する。compositor kill 後に再起動またはコンソール復帰を serial で確認する。 |
| 10 | **文書と不変条件を同期する** | 振る舞いを変えるコミットは `README.md`、`AGENTS.md`、この文書の該当箇所を同じコミットで更新する。設計判断は決定ログに残す。 | レビューで docs 更新を確認する。決定ログにない設計変更を拒否する。 |

## 4. アーキテクチャ

basalt は次の 5 層で構成する。依存方向は **app → rt → ABI → kernel**、**service → rt**、**image → manifest** とする。逆依存を作らない。

| 層 | 契約 | 差し替え |
|---|---|---|
| **kernel** | プロセス、CPU、メモリ、最小 IPC (パイプ・待ち合わせ)、IRQ、ブートストラップ用ドライバ (AHCI、virtio-net、PS/2、serial、framebuffer) を持つ。VFS と UDP は fs/socket インターフェースの裏でカーネル内に置く。 | 実行時には差し替えない。ABI の範囲で再ビルド/再起動する。アプリ/サービスをリンクしない。 |
| **rt** | no_std の静的ランタイム。syscall ラッパー、アロケータ、argv、整形、ファイル/tty/stream/socket I/O を提供する。現行 `ulib` を発展させる。 | アプリごとに静的リンクし、ビルド時に差し替える。ABI だけに依存する。 |
| **services** | compositor、netd、pty、supervisor。ユーザ空間で動き、supervisor が再起動する。 | base image の manifest で差し替える。カーネルを再ビルドしない。 |
| **apps** | shell、editor、pager、ファイルツール、ターミナルエミュレータ。ユーザ空間で動く。 | base image の manifest で差し替える。カーネルを再ビルドしない。 |
| **image** | manifest とファイル群。base image の内容を宣言し、build の入力になる。 | 差し替え可能。同じ manifest から再現可能に作る。 |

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
| 現行 ABI を維持し、capability/handle/namespace への全面書き換えをしない。追加は後方互換にする。 | 2026-12-10 / 基線 | handle/namespace/message への全面移行 | 単一ユーザの個人用。GUI/net/CUI が先。ABI は Linux 依存ではなく、46 syscall・61 ホストテスト・シェル・ジョブ制御を守る方が軽量。 | 未信頼アプリを動かす、マルチユーザにする、GUI のサンドボックスが必要になる、fd/プロセスモデルが GUI/net を計測上塞ぐ、のいずれか。 |
| エディタは base image のアプリとし、コア/rt に入れない。 | 2026-12-10 / 基線 | カーネル内蔵エディタ、rt 内蔵エディタ | 差し替え可能、故障隔離、manifest で管理できる。エディタは特権を必要としない。 | エディタが特権機能を要求する場合 (想定しない)。 |
| コンポジタはユーザ空間サービスとし、GUI ポリシーをカーネルに置かない。 | 2026-12-10 / 基線 | カーネル内コンポジタ、カーネル内フォーカス/配置 | ポリシーをカーネル外に保ち、差し替え/再起動を可能にする。TCG でも damage 描画で軽量にできる見込み。 | ユーザ空間で性能が出ず、kernel assist が必要になった場合。ただしポリシーは移さない。 |
| GUI ターミナル用に pty を P10 で追加する。 | 2026-12-10 / P10 | パイプのみ、カーネルコンソールのみ | 既存 shell の termios/ジョブ制御/シグナルをそのまま使うには疑似端末が要る。端末ごとのサイズも持てる。 | pty なしで terminal emulator がジョブ制御を満たせる場合 (想定しない)。 |
| FAT write を維持し、object store を今作らない。 | 2026-12-10 / 基線 | native log store、FAT read-only | ホストとの交換と日常データに FAT write が必要。既にテスト済み。object store は書き換えであり、GUI/net を遅らせる。 | クラッシュ整合性・容量・名前で日常利用が破綻したとき。その場合も小さな journaled store に限定する。 |
| TCP は P13 で STREAM socket ABI の裏に追加する。 | 2026-12-10 / P13 | TCP を今作る、UDP only を続ける、ユーザ空間 TCP を先に作る | アプリの ABI を変えない。UDP/virtio の投資を保つ。TCP の状態機械とテストを独立に育てる。 | 外部ネットワークが最優先になったとき。P13 を前倒しする。 |
| rt は静的とし、共有 libc/動的リンクを持たない。 | 2026-12-10 / 基線 | libc、共有ライブラリ、動的リンカ | no libc の制約、決定性、小メモリ、単純ブート。 | アプリのサイズ/再ビルドコストが支配的になったとき。それでも静的リンクを先に検討する。 |
| ドライバはまずカーネルに置き、後でインターフェースの裏でユーザ空間へ移せるようにする。 | 2026-12-10 / 基線 | 今すぐユーザ空間ドライバ、マイクロカーネル | 現行 AHCI/virtio/PS2 が動いている。DMA/IRQ grant の risk を後回しにし、GUI/net を優先する。 | ドライバ故障の隔離やハードウェア拡張が必要になったとき。ABI を変えずに移す。 |
| base image を `image/manifest` で宣言する。 | 2026-12-10 / P8 | build.sh の暗黙ファイル列挙、手作業 image | 差し替え可能性 (成功条件 d)、再現性、アプリ/サービスの境界を明確にする。 | manifest が複雑化しすぎたとき。宣言性は保つ。 |
| プロセス上限は P11 で 16 に上げる。32 は必要時のみ。 | 2026-12-10 / P11 | 8 のまま、いきなり 32 | GUI で compositor/terminal/shell/editor/netd が同時に必要。16 なら kernel stack は 16 × 32 KiB = 512 KiB。 | 16 で足りない、またはメモリ予算を超える場合。32 は +768 KiB を測ってから。 |

## 7. ロードマップ P8–P14

基準は current `main`。各フェーズは前フェーズの品質ゲートを満たしてから開始する。CUI を先にし、GUI は継ぎ目の後、ネットは最後に置く。

| Phase | 主題 | Demo | Serial assertion | メモリ予算 | やらないこと |
|---|---|---|---|---|---|
| **P8 CUI I** | エディタ、pager、`mv`、`cp -r`、`rm -r`、`head/tail/sort`、shell の引用/glob/変数/`&&`/`;`、履歴、winsize、fd 64、jobs 16、base image manifest | 5 日間の dogfood。ノート編集、README 閲覧、ファイル整理、ジョブ操作。 | `edit: saved N`、`pager: ok`、`shell: glob/quote ok`、`winsize`、`mv: ok`、`meminfo ≤8 MiB`、manifest と image の一致。 | ユーザバッファ ≤128 KiB、fd/jobs の増分 ≤8 KiB。CUI 総計 ≤8 MiB。 | GUI、net、procs>8、pty、TCP。 |
| **P9 CUI II** | `sync`、原子的 rename、クラッシュ整合性、故障注入、ホスト交換、時刻設定、設定ファイル | 書き込み中に QEMU を kill → 再起動 → `fsck` clean。ホストとファイル交換。`date -s` と config。 | `fsck: clean`、`rename: atomic`、`time: set`、`config: ok`、`meminfo ≤8 MiB`。 | 追加 ≤64 KiB。CUI 総計 ≤8 MiB。 | GUI、net、TCP。 |
| **P10 継ぎ目** | `shm`、`fb_info/map`、`input` + PS/2 マウス、`wait`、`pty`、STREAM socket の予約 | `fbtest` が矩形を描く。`mousetest` が座標を出す。`waitt` が入力/ソケット/子/timeout を待つ。`sock: stream enotsup`。pty で shell。 | `fb: 1024x768`、`input: mouse`、`wait: ok`、`pty: ok`、`sock: stream enotsup`。 | カーネル +≤64 KiB、イベントリング 2 KiB、shm テスト 256 KiB (ユーザ)。CUI ≤8 MiB。 | compositor、DHCP/DNS、TCP。 |
| **P11 GUI** | compositor、shm サーフェス、damage、pty ターミナル、タイリング、フォーカス、procs 16 | GUI で shell/エディタ。2 枚のタイル端末。クリックでフォーカス。 | `gfx: up`、`surface 640x400`、`damage N`、`focus term1`、`term: ready`、`procs: 16`、`meminfo ≤16 MiB`。 | fb 3 MiB (1024×768)、サーフェス 1.5 MiB、pty 8 KiB、スタック 128 KiB、procs +256 KiB。GUI 総計 ≤16 MiB。 | ツールキット、GPU、アニメーション、重なりウィンドウ、クリップボード、X11/Wayland。 |
| **P12 net** | netd、DHCP、DNS、外部 UDP、broadcast | DHCP で IP、DNS 解決、ホストと UDP echo。 | `netd: dhcp`、`dns: ok`、`udp: echo`、`wait: sock`。 | +≤256 KiB (ソケット 16、netd/DNS)。GUI 後 +≤1 MiB の範囲。 | TCP、TLS、IPv6、実機 NIC の網羅。 |
| **P13 TCP** | STREAM ソケット、再送/ウィンドウ、ホストプロキシ | ホストへ TCP echo、小さな HTTP GET。 | `tcp: connect`、`tcp: echo`、`tcp: close`、host `tcp: ok`。 | +≤512 KiB (16 ストリーム)。net 増分 ≤1 MiB。 | TLS、HTTP サーバ、IPv6、ゼロコピー、ユーザ空間 TCP。 |
| **P14 堅牢化** | 電源断、バックアップ、性能、予算固定、1 週間運用 | GUI+net+CUI で 1 週間。電源断テスト。 | `meminfo` 予算、`fsck: clean`、`gfx: fps`、`procs: 16`、全シャード `OK`。 | 増やさない。総計 ≤17 MiB。 | capability 全面書き換え、マルチユーザ、32 procs (必要時のみ)、X11/Wayland。 |

- P8 の 5 日 dogfood が失敗したら P10 に進まない。エディタ/pager/shell の摩擦を直す。
- P11 の GUI は 1024×768 を既定とする。1280×800 はメモリ予算内でのみ有効にする。
- P12/P13 のネットは、可能なら P11 の GUI と独立にテストできるよう、netd をコマンドラインからも起動できるようにする。

## 8. 品質ゲート

コミット/マージは次をすべて満たす。

- **lint**: `scripts/lint.sh` が通る (`cargo fmt --all --check` と全クレートの clippy `-D warnings`)。
- **host tests**: `scripts/unit.sh` が通る。現在は 61 テスト。純粋ロジックは `kcore` に置き、ホストで検査する。
- **5 シャード**: `scripts/test.sh` の `boot/kern/sh/fs/net` がすべて `test: OK`。TCG で決定的に通る。
- **frames**: 各シャードの `frames:` 行の free 数がリークなく一致する。クラッシュ/例外は文書化されたトリガ以外で出さない。
- **CI**: `.github/workflows/ci.yml` が lint → unit → test の順で通る。
- **メモリ**: `meminfo`、`gfxstats`、`netstats` を各フェーズで測定し、CUI ≤8 MiB、GUI ≤16 MiB、net +≤1 MiB (総計 ≤17 MiB) を検査する。超過は失敗にする。
- **文書**: 振る舞いを変えたコミットは `README.md`、`AGENTS.md`、この文書を同じコミットで更新する。設計判断は決定ログに残す。
- **弱体化の禁止**: テストの削除、スキップ、条件緩和で通さない。意図的な仕様変更はテストと文書を同時に更新し、決定ログに理由を残す。
- **ハードウェア経路のテスト専用コマンド禁止**: ハードウェア経路のためにカーネルシェルへテスト専用コマンドを追加しない。既存コマンド、serial、ホスト側の検査で確認する。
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
| **handle** | カーネルが返す不透明な整数。fd、socket、shm などを指す。現行 ABI では fd/オブジェクト ID であり、capability モデルではない。 |
| **service** | ユーザ空間で動く常駐プロセス。compositor、netd、pty、supervisor。 |
| **app** | ユーザ空間のプログラム。shell、editor、pager、ファイルツール、ターミナルエミュレータ。 |
| **surface** | shm 上に置くクライアント所有のピクセルバッファ。 |
| **damage** | サーフェスの更新矩形リスト。コンポジタは damage だけを fb に反映する。 |
| **manifest** | base image の内容を宣言するリスト。`image/manifest` を build の入力にする。 |
| **shm** | 複数プロセスで共有するメモリオブジェクト。 |
| **pty** | master/slave の疑似端末。GUI のターミナルエミュレータと shell の間に置く。 |
| **STREAM** | TCP 用の信頼性あるバイトストリーム socket 種別。P13 までは未実装。 |
| **supervisor** | サービス/アプリの故障を検知し、再起動するサービス。 |
| **base image** | manifest から作る起動イメージ。アプリ/サービスを差し替えてもカーネルを再ビルドしない。 |
| **fs/socket interface** | カーネル内の VFS/UDP 実装をアプリから隠す境界。実装を後で移しても ABI を変えない。 |
| **kernel shell** | 開発/復旧用のフォールバック。通常の UI はユーザ空間 shell。 |
