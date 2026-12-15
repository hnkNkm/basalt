# basalt 設計憲章

この文書は basalt の**規範**である。`README.md` は現在の機能と使い方、`AGENTS.md` は現在の実装と不変条件を説明する。現在の実装状態は `README.md`/`AGENTS.md` を正とし、将来の方向と規範はこの文書を正とする。設計判断が衝突した場合、この文書が優先する。規範は「〜する / 〜しない」で書き、例外は第 6 節の決定ログに残す。

## 1. 目的

basalt は、作者が日常のテキスト作業を Unix 風 CUI で行え、将来は自作 GUI と外部ネットワークへ拡張できる、軽量で決定的な個人用 OS である。

成功条件は次の 4 つとする。

- **(a) 5 日間の dogfood**: 連続 5 日、この OS だけをローカル作業 (ノート、README、ファイル管理、ジョブ) に使い、データ損失がゼロである。毎日の作業ログと、クラッシュなしの通常使用の終了後にホスト側で `fsck.fat -n` を実行し、**完全に clean** であることで確認する。
- **(b) 5 シャード + ホストテスト**: `scripts/test.sh` の `boot/kern/sh/fs/net` がすべて通り、`scripts/unit.sh` が通り、同じ入力で同じ結果になる。`test: OK` と frames のリークなしを必須とする。
- **(c) メモリ予算**: 約 7 MiB（1,800 frames 前後、fb 除く）の実測基準をもとに、frames は CUI 8 MiB 以下、GUI 16 MiB 以下、net は GUI 後から 1 MiB 以下の増分に収める (frames 総計 17 MiB 以下)。この基準は環境ごとの測定値であり、±数十 frames 程度は変動する。GOP framebuffer は別計上とする。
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
- TCP は P13 まで実装しない。TLS は当面実装しない。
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

現状 (2026-12-15): kernel は frames/process/最小 IPC/IRQ/AHCI/virtio/PS2/serial/fb console に加え、P10.0 の `SYS_FB_INFO` (ユーザフレームバッファ map) と `SYS_INPUT` + PS/2 マウス (イベントリング) を持つ。VFS/UDP はカーネル内にある。shm、`wait_any`、pty、compositor、netd、supervisor はまだない。base image は `image/manifest` で宣言し、shell は引用・変数・glob・`;`/`&&`/`||`・履歴を持つ。固定上限は 8 プロセス、64 fd、16 ジョブ、8 UDP ソケット、1 物理コンソール。ABI は `int 0x80`、0–51 の 52 番号のうち 16 は予約で、51 個が定義済み。P11 で procs 16、P12 で sockets 16 にする。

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
| **P10 継ぎ目** | `shm`、`fb_info/map`、`input` + PS/2 マウス、`wait_any`（複数待ち。既存 `SYS_WAIT=10` とは別）、`pty`、STREAM socket の予約 | `fbtest` が矩形を描く。`mousetest` が座標を出す。`waitt` が入力/ソケット/子/timeout を `wait_any` で待つ。`sock: stream enotsup`。pty で shell。 | `fb: 1024x768`、`input: mouse`、`wait_any: ok`、`pty: ok`、`sock: stream enotsup`。 | カーネル +≤64 KiB、イベントリング 2 KiB、pty 16 KiB (2 ペア; P11 の 2 端末用)、shm テスト 256 KiB (ユーザ)。CUI frames ≤8 MiB。 | compositor、DHCP/DNS、TCP。 |
| **P11 GUI** | compositor、shm サーフェス、damage、pty ターミナル、タイリング、フォーカス、procs 16 | GUI で shell/エディタ。2 枚のタイル端末。クリックでフォーカス。 | `gfx: up`、`surface 640x400 ×2`、`damage N`、`focus term1`、`term: ready`、`procs: 16`、`meminfo ≤16 MiB (frames; fb 別)`、`fb: 3 MiB`。 | サーフェス 2.0 MiB (640×400×4 ×2)、compositor 64 KiB + terminal 64 KiB = 128 KiB のユーザスタック、procs +256 KiB。frames ≤16 MiB。fb 3 MiB (1024×768) は別。 | ツールキット、GPU、アニメーション、重なりウィンドウ、クリップボード、X11/Wayland。 |
| **P12 net** | netd、DHCP、DNS、外部 UDP、broadcast、ソケット 8→16 | DHCP で IP、DNS 解決、ホストと UDP echo。 | `netd: dhcp`、`dns: ok`、`udp: echo`、`wait_any: sock`。 | +≤256 KiB (ソケット 8→16 で +約94 KiB、netd/DNS)。frames の増分 ≤1 MiB。 | TCP、TLS、IPv6、実機 NIC の網羅。 |
| **P13 TCP** | STREAM ソケット、再送/ウィンドウ、ホストプロキシ | ホストへ TCP echo、小さな HTTP GET。 | `tcp: connect`、`tcp: echo`、`tcp: close`、host `tcp: ok`。 | +≤512 KiB (16 ストリーム)。frames の net 増分 ≤1 MiB。 | TLS、HTTP サーバ、IPv6、ゼロコピー、ユーザ空間 TCP。 |
| **P14 堅牢化** | 電源断、バックアップ、性能、予算固定、1 週間運用 | GUI+net+CUI で 1 週間。保存中に電源断 → 再起動 → 対象ファイルが旧版か新版のどちらか。ホストの `fsck.fat -n` は構造破壊なし（許容: FSInfo hint、`*.tmp` の残骸）。 | `meminfo` 予算 (frames)、`save: old-or-new`、`fsck: no structural (host)`、`gfx: fps`、`procs: 16`、全シャード `OK`。 | 増やさない。frames ≤17 MiB; fb は別。 | capability 全面書き換え、マルチユーザ、32 procs (必要時のみ)、X11/Wayland。 |

- **P8.0 (端末能力)**: コンソールに VT100/ANSI の最小部分集合 (CUP/ED/EL/SGR 反転/DECTCEM/CR、分割シーケンス対応) と `TIOCGWINSZ` を追加する。全画面アプリ (エディタ、pager) はこの端末能力に依存する。
- **P8.3 (シェル言語と base image)**: fd を 64、shell のジョブ表を 16 にし、引用・`$NAME`/`${NAME}`/`$?`・`;`/`&&`/`||`・glob・32 行履歴を追加する。FAT の base image は `image/manifest` の class/name/source/順序だけから作り、host staging も source 列から導出し、app を差し替えても kernel class の image バイトが変わらないことをホストで検査する。シェル変数は子へ export しない (exec に env がない)。
- **P10.0 (fb_info と input の一部)**: 共有フレームバッファは全ユーザアドレス空間に 1:1 の USER read/write (`PCD`, `DEV_NOFREE`) でマップし、`SYS_FB_INFO` が stride/width/height/shift を返す。カーネルコンソールは SMAP 下で `cpu::with_user_access` により RFLAGS.AC を立てて描画する。`SYS_INPUT` は 2 KiB のイベントリング (128 件) から `InputEvent` (16 バイト) を最大 64 件コピーし、空なら `Wait::Input` でブロックする (`INPUT_NONBLOCK` で 0)。IRQ12 (`VEC_MOUSE` 44) は 8042 の AUX ビット (bit5) を確認して PS/2 マウスの 3 バイトパケットだけを読み、dx/dy (y は下向き正) とボタンを push する。`fbtest` と `inputtest` を kern シャードで warm-up + measured の 2 回検査する。`wait_any`、`shm`、`pty`、STREAM ソケットは未実装で、定数 (52–56) のみ。
- **P9.0 (rename/sync と atomic save)**: FAT のファイル rename は同一ディレクトリのファイルだけを対象にし、旧名と target の全 LFN/short エントリが同一 512 バイトセクタにある場合はその 1 セクタを書き換えて新名の作成と旧名の削除 (replace では target の更新) を同時に行う same-sector fast path とする。セクタをまたぐ場合は新名を作成・FLUSH してから旧名を削除する slow path を使い、その共有チェーンの window は editor の recovery sweep が解消する。ジャーナルは持たない。失敗でクラスタを解放しない。open node は移動先へ追随し、mount 越え・dir・cross-directory は拒否する。tmpfs も editor 用に in-memory rename を持つ。`SYS_SYNC` は dirty node、FAT 全コピー/FSInfo、AHCI FLUSH CACHE を順に確定する。editor の保存は target の 8.3 alias `FILE.TMP` を write → close/commit → `sync` し、`FILE` があれば `FILE`→`FILE.BAK`、`FILE.TMP`→`FILE`、`FILE.BAK` unlink の順に行う。各 rename は同一セクタの fast path だけを通し、失敗時は可能な限り temp を消してバッファを保持する。
- **P9.2 (recovery sweep)**: editor 起動時に対象ディレクトリの `FILE.TMP`/`FILE.BAK` を調べ、`FILE` あり + TMP は FILE を残して TMP を削除、`FILE` なし + TMP は TMP→FILE (新版)、`FILE.BAK` + `FILE` は BAK を削除、`FILE.BAK` + `FILE` なし + TMP なしは BAK→FILE (旧版) とする。同じ内容の重複名 (crash の create/delete window が同じチェーンを 2 名で参照) は rename replace で survivor のチェーンを解放せずに重複名を消す。rename/unlink の失敗、lost chain、曖昧さでは `recovery: unresolved <path>` を出してファイルを残し、ループ・停止しない (root `SAVE.HOLD` 時だけ serial マーカー、通常は `edit: <path>: recovery unresolved`)。
- **P9.1 (time/config)**: `SYS_SETTIME` は CMOS RTC を UTC で設定し (2000–2099、SET bit、BCD/12h/24h を保存; 任意プロセス)、`date -s <unix>` から読める。`CONFIG.TXT` は sh 起動時に読む 1 行 1 個の `NAME=value` (literal、export なし) とし、manifest の data で配布する。
- P9 の未実装/限界: FAT のディレクトリ rename・cross-directory move は未対応。rename は同一セクタを one-write fast path、またぐ場合を create/delete slow path とし、セクタ書き込みの原子性と共有チェーン window に依存する (ジャーナルなし)。`scripts/p9_crash.py` は editor の保存 4 点 (temp-write/rename/renamed/old-or-new) で QEMU を kill し、生 image の fsck を記録して再起動・recovery sweep 後の旧版/新版と fsck を検査する決定的な故障注入であり、rename の途中状態や実際の電源断を再現するものではない。生 image の `*.TMP`/`*.BAK` と cross-link/lost-chain window は許容し、回復後の構造破壊だけを失敗にする。`build/p9-crash.log` と `build/p9-crash/` のケース別 raw/final image・serial・fsck-raw/fsck-after-recovery を証跡として残す。`save: renamed` の raw window は共有チェーン (cross-link) を作り、recovery が survivor のチェーンを解放しないことも検査する。通常使用の fsck は clean を要求し、P8 の 5 日 dogfood / P10 ゲートは未達のまま。
- P8 の 5 日 dogfood が失敗したら P10 に進まない。エディタ/pager/shell の摩擦を直す。
- P9/P14 の `fsck: no structural` は serial ではなく、QEMU 終了後にホストで `fsck.fat -n` を実行するホスト検査である。クラッシュ後は対象ファイルが旧版か新版のどちらかで、cross-link/lost chain/directory corruption がないことを要求する。通常使用 (クラッシュなし) は完全 clean を要求する。ゲストに fsck コマンドは要求しない。
- P11 の GUI は 1024×768 を既定とする。1280×800 は fb 4 MiB の別枠を許容し、frames は同じ予算に収める。
- P12/P13 のネットは、可能なら P11 の GUI と独立にテストできるよう、netd をコマンドラインからも起動できるようにする。

## 8. 品質ゲート

コミット/マージは次をすべて満たす。

- **lint**: `scripts/lint.sh` が通る (`cargo fmt --all --check` と全クレートの clippy `-D warnings`)。
- **host tests**: `scripts/unit.sh` が通る。現在は 71 テスト。純粋ロジックは `kcore` に置き、ホストで検査する。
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
| **handle** | この文書では fd や将来の shm/surface を指す総称。現行 ABI は fd 0–63 と、socket fd が内部で指す socket table index だけで、統一オブジェクト ID や shm はない。capability モデルではない。 |
| **service** | ユーザ空間で動く常駐プロセス。compositor、netd、pty、supervisor。 |
| **app** | ユーザ空間のプログラム。shell、editor、pager、ファイルツール、ターミナルエミュレータ。 |
| **surface** | shm 上に置くクライアント所有のピクセルバッファ (P11)。 |
| **damage** | サーフェスの更新矩形リスト。コンポジタは damage だけを fb に反映する。 |
| **manifest** | base image の内容を宣言するリスト。`image/manifest` を build の入力にする (P8)。 |
| **rename / save** | FAT の `rename` はディレクトリエントリの書き換えで、ジャーナルされず crash-atomic ではない。アプリの保存は `FILE.TMP`/`FILE.BAK` と `sync`/close 後の same-sector rename を使い、クラッシュ後の editor 起動時に recovery sweep を実行して旧版か新版のどちらか (混在しない) を目標にする。raw image の `*.TMP`/`*.BAK` と cross-link/lost-chain window は許容する。 |
| **shm** | 複数プロセスで共有するメモリオブジェクト (P10)。 |
| **pty** | master/slave の疑似端末。GUI のターミナルエミュレータと shell の間に置く (P10)。 |
| **STREAM** | TCP 用の信頼性あるバイトストリーム socket 種別。P13 までは未実装。 |
| **wait_any** | 複数オブジェクトの準備完了を待つ新しい syscall。既存の `SYS_WAIT=10` (子の回収) とは別の番号を使う。 |
| **supervisor** | サービス/アプリの故障を検知し、再起動するサービス。 |
| **base image** | manifest から作る起動イメージ。アプリ/サービスを差し替えてもカーネルを再ビルドしない。 |
| **fs/socket interface** | カーネル内の VFS/UDP 実装をアプリから隠す境界。実装を後で移しても ABI を変えない。 |
| **kernel shell** | 開発/復旧用のフォールバック。通常の UI はユーザ空間 shell。 |
