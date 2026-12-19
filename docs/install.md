# インストール

EgoPulse は単一バイナリとして配布されます。Linux（x86_64 / arm64）と macOS（Apple Silicon）に対応しています。

## 推奨パッケージ（Linux）

Linux では `bash` / `grep` / `find` ツールの子プロセスを bubblewrap（`bwrap`）で隔離し、EgoPulse の私有データと秘密を見えなくします。システムのディレクトリ（`/usr/bin` 等）へ導入してください。

```sh
sudo apt install bubblewrap   # Debian / Ubuntu
```

`bwrap` がない、または起動できない環境（ユーザー名前空間制限など）では隔離なしで実行されます。状態は起動時ログと `/api/status` の `bash_sandbox` で確認できます。

## ワンライナーインストール

```sh
curl -fsSL https://raw.githubusercontent.com/endo-ly/egopulse/main/scripts/install.sh | bash
```

OS とアーキテクチャを自動判別し、最新バイナリを `$HOME/.local/bin/egopulse` に配置します。

## 手動インストール

[GitHub Releases](https://github.com/endo-ly/egopulse/releases/latest) から環境に合ったアーカイブを取得し、配置します。`<version>` はバージョン番号（例: `2026.8.23`）に置き換えてください。検証用に `SHA256SUMS.txt` が添付されています。

```sh
curl -fsSL -o egopulse.tar.gz \
  "https://github.com/endo-ly/egopulse/releases/latest/download/egopulse-<version>-x86_64-unknown-linux-gnu.tar.gz"
tar -xzf egopulse.tar.gz
install -m 0755 egopulse "$HOME/.local/bin/egopulse"
```

## 確認・更新・次のステップ

```sh
egopulse --version   # 動作確認
egopulse update      # 最新リリースへ更新
egopulse setup       # 初期セットアップ
```

systemd での常駐化は `egopulse gateway install` で行います。
