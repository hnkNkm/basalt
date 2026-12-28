# hello-sdk

basalt のリング3 ランタイム `ulib` を外部プロジェクトから使う最小テンプレートです。
リポジトリの workspace には属さず、`[workspace]` を自前で持ち、`ulib` を
`path = "../../crates/ulib"` で参照します。

## ビルド

リポジトリの Nix devShell 内で:

```sh
cd examples/hello-sdk
cargo build --release
```

`cargo build --release --target x86_64-user` でも同じです。出力は
`target/x86_64-user/release/hello-sdk` です。

## 実行

`ulib` のビルドにはリポジトリのユーザ ABI ターゲットが必要です。この
ディレクトリの `.cargo/config.toml` がターゲット (`x86_64-user`)、リンカ
スクリプト (`link.ld`)、`RUST_TARGET_PATH`、`RUSTC_BOOTSTRAP`、`build-std`
を設定します。

- クイックにイメージへ入れる: リポジトリルートで
  `scripts/install-app.sh examples/hello-sdk/target/x86_64-user/release/hello-sdk`
  を実行し、ゲストの sh から `HELLO-SDK` かカーネルシェルから
  `run HELLO-SDK.ELF` で起動します。
- ベースイメージに含める: この例は `scripts/build.sh` がビルドして
  `image/manifest` の `HELLO_SDK.ELF` として投入します。

## ファイル

- `Cargo.toml`: 独立 workspace と `ulib` 依存
- `.cargo/config.toml`: `x86_64-user` ターゲット設定
- `x86_64-user.json`, `link.ld`: リポジトリの `user/x86_64-user.json` と
  `user/link.ld` のコピー。ターゲット/リンカ規約を変えたら同期すること
- `src/main.rs`: `_start(argc, argv)` のデモ (argc/argv, pid/ppid, getrandom)

詳細な手順・制約・エラー対処は `docs/sdk.md` を参照してください。
