# azooKey for Windows

> [!IMPORTANT]
> このリポジトリは [fkunn1326/azooKey-Windows](https://github.com/fkunn1326/azooKey-Windows) からの fork です。

[AzooKeyKanaKanjiConverter](https://github.com/azooKey/AzooKeyKanaKanjiConverter)を利用したWindows版IMEです。

> [!WARNING]
> 現在開発中であるため、安定性や機能に関しては保証できません。使用する際は自己責任でお願いします。

# インストール方法
[Release](https://github.com/batao9/azooKey-Windows/releases)からazookey-setup.exeをダウンロードし、インストーラーを実行してください。
こちらは [fkunn1326/azooKey-Windows](https://github.com/fkunn1326/azooKey-Windows) の fork ですので注意してください。

インストールには管理者権限が必要です。インストール後は標準ユーザーを含む各ログオンセッションで launcher・変換サーバー・候補 UI が通常権限で自動起動し、サーバーの再起動要求は操作したセッションにのみ作用します。

# 機能

- [x] ライブ変換
- [x] ライブ変換中の読みを表示するルビ表示
- [x] Zenzaiを使用したニューラルかな漢字変換
- [x] 変換の学習
- [x] ユーザ辞書の登録・検索・インポート・エクスポート
- [x] 英語キーボード向け変換オプションの設定
- [x] 句読点確定
- [x] 選択した確定文字列の再変換
- [x] 誤入力の補正機能（実験的機能、デフォルトOFF）
- [x] 英単語の混在変換（実験的機能、デフォルトOFF）
- [x] Jevによる候補選択（実験的機能）

# 設定

## 全般設定

### 基本設定
- 句読点
- 記号
- スペースの入力
- テンキーからの入力
- 再変換:
  - `Win + /`（既定）、`変換`、`Shift + 変換`、`Space`、無効から選択できます。
  - 確定済み文字列を選択して再変換キーを押すと候補を表示します。`Escape` では元の文字列へ戻ります。
  - 再変換中は候補の移動・確定・取消と、候補を確定して続ける文字入力を利用できます。読みや文節の直接編集は行いません。
  - `Space` を選んだ場合も、文字列が選択されていなければ通常のスペース入力として扱います。
- ライブ変換中の読み表示 / 高さ調整

### キー設定
- ローマ字テーブル:
  - 設定画面から Google IME 型の行テーブル（入力 / 出力 / 次の入力）を編集できます。

### 半角全角設定
日本語入力時の文字幅はカテゴリごとに `半角 / 全角` を設定できます。

### 実験的機能
詳細設定の「英単語の混在変換」を有効にすると、`kyouhagoogledekensaku` を `今日はgoogleで検索` のように、入力モードを切り替えずに変換できます。初期対応は組み込みの英単語・技術用語が対象です。ローマ字として自然に読める `sushi` や `make` などは日本語を優先します。英字の大文字小文字を保持し、英字区間の途中での文節伸縮・部分確定にも対応します。詳しい入力・編集契約は [英単語混在変換](docs/mixed-input-conversion.md) を参照してください。

全般設定の末尾にある「誤入力の補正機能」を有効にすると、PCキーボードの打ち間違いに対する補正候補を表示します。通常の入力候補は残したまま、`しますた` から `しました`、`ごかくにおねがいします` から `ご確認お願いします` などを候補化します。この機能はデフォルトで無効です。

### 句読点確定
基本設定の「句読点確定」を有効にすると、変換中に対象記号を入力した時点で現在の変換結果を確定し、続けて対象記号を入力します。対象は句読点、`！`、`？` から個別に選択できます。

## ユーザ辞書

設定の「ユーザ辞書」で読みと単語を最大1,000件まで登録できます。50件ずつ表示し、検索は全件が対象です。読みと単語のどちらでも検索でき、ひらがなとカタカナ、英字の大文字と小文字を区別しません。編集したら「保存」で変換に反映します。

### 他のIMEから移行する

1. Microsoft IME のユーザー辞書ツールまたは Google 日本語入力の辞書ツールから、単語一覧をテキストファイルに書き出します。
2. 「インポート」でファイルを選び、先頭の例、追加件数、重複・無効・上限超過の件数を確認します。
3. 「〇件を追加」で編集中の一覧の末尾に追加し、「保存」を押します。既存の単語は上書きしません。

読みと単語の2列だけを取り込みます。品詞とコメントは保持しません。読みのかな表記を揃えた上で同じ読みと単語の組み合わせは重複とし、空欄・不正な行・上限を超えた分とともに除外します。

- 入力は4 MiB以下のタブ区切り（.txt、.tsv）またはカンマ区切り（.csv）です。1行に1件、読み・単語・品詞（任意）・コメント（任意）の順で指定します。CSVではダブルクォートで囲ったカンマを扱えます。フィールド内改行は非対応です。
- 文字コードはUTF-8、BOM付きUTF-16、Shift_JISに対応します。文字化けする場合はUTF-8で保存し直してください。
- 「エクスポート」は未保存の編集と検索で非表示の行を含む全件を書き出します。MS-IME用はBOM付きUTF-16LE、Google 日本語入力用はUTF-8のタブ区切りです。品詞は「名詞」になります。

### 入力モード切替ショートカット
- `半角/全角`: 入力モード切り替え（英数/ひらがな）
- `VK_IME_ON` (`0x16`): ひらがな入力へ切替
- `VK_IME_OFF` (`0x1A`): 英数入力へ切替

英語キーボードでは以下のショートカットも設定可能です。
- `Ctrl + Space`: 入力モード切替（英数/ひらがなかな）
- `` Alt + ` ``: 入力モード切替（英数/ひらがなかな）

### 変換中ショートカット
- `Ctrl + Enter`: 先頭文節のみを確定
- `Ctrl + ↓`: 現在文節を確定して次文節へ移動
- `Shift + ← / →`: 文節境界を前後に調整
- `Shift + A〜Z`: 一時英字モードで未確定入力（確定操作または `Shift` 単独押下で解除）

## Zenzai

### 変換プロファイル
設定で変換プロファイルを指定すると、プロファイルに応じた変換候補が表示されます。

Zenzaiを有効にして、変換精度を向上させます。
CPUバックエンドは AVX 対応 CPU が必要です。未対応環境では標準変換へ自動フォールバックします。

### バックエンド
以下の3種類のバックエンドをサポートしています。

- **CPU**: 動作が非常に遅いため、非推奨です。AVX 対応 CPU が必要で、未対応環境では標準変換へフォールバックします。
- **CUDA**: NvidiaのGPU専用。[CUDA Toolkit 12系](https://developer.nvidia.com/cuda-downloads)をインストールする必要があります。
- **Vulkan**: GPUのドライバーに標準で含まれているため、追加のインストールは不要です。

# コミュニティ

## 開発を支援する
- [GitHub Sponsors (Miwa)](https://github.com/sponsors/ensan-hcl): 変換エンジンの開発者
- [Patreon (fkunn1326)](https://www.patreon.com/c/fkunn1326): Windowsに移植した人

## 開発に参加する

### 開発環境のセットアップ

- [Rust](https://www.rust-lang.org/tools/install)
- [Swift for Windows](https://www.swift.org/install/windows/) (Swift 6.0以上)
- [protoc](https://protobuf.dev/installation/)
- [node.js](https://nodejs.org/en/download/)
- [inno setup](https://jrsoftware.org/isinfo.php)

### ビルド

#### リポジトリのクローン
```
git clone https://github.com/fkunn1326/azookey-Windows --recursive
```
`--recursive`オプションを付けて、サブモジュールも一緒にクローンしてください。

#### cargo-makeのインストール
```
cargo install --force cargo-make
```

#### ビルド

`cargo make build` は固定リビジョンの変換エンジンをビルド用ディレクトリに取得し、学習辞書の非同期保存に必要な変更を適用します。SwiftPM を単独で使う場合は、リポジトリ直下で先に `node scripts/prepare-learning-converter.mjs` を実行してください。

```
cargo make build [--debug/--release]
```
`--debug`オプションを付けるとデバッグビルド、`--release`オプションを付けるとリリースビルドになります。必ずどちらかを指定してください。

`build`フォルダーが作成され、ビルドされた実行ファイルが格納されます。

配布用インストーラーは Inno Setup で作成する `build/azookey-setup.exe` の 1 種類です。Tauri は設定アプリ `frontend.exe` のビルドにのみ使用し、Tauri/NSIS インストーラーは生成・同梱しません。`frontend.exe` を含むアプリ本体、IME DLL、サーバー、UI、ランチャー、辞書、Zenzai model、llama backend は Inno installer が `{autopf}\Azookey`（通常は `C:\Program Files\Azookey`）に配置します。設定・学習・ログ・`EngineRuntime` は `%APPDATA%\Azookey`、候補 UI の WebView2 data は `%LOCALAPPDATA%\Azookey\ui-webview` に保存します。

変換学習を有効にすると、確定した内容は次の変換から利用できます。学習辞書は最後の確定から5秒後、連続入力中は最初の未保存の確定から60秒後を目安に保存します。保存中の追加分は次回にまとめます。正常終了・設定からの再起動・保存先の変更時には未保存分を書き出します。保存に失敗すると5秒後に再試行します。強制終了や停電、保存失敗が続いた場合は、最後に保存できた後の学習が失われることがあります。

`launcher.exe`を通常権限で実行すると、そのログオンセッションの azookey の変換エンジンと候補 UI が起動します。

また、IMEを登録する際は以下のように`regsvr32.exe`を使用して登録する必要があります。
```c
regsvr32.exe "path/to/build/azookey_windows.dll" /s
regsvr32.exe "path/to/build/x86/azookey_windows.dll" /s
```
逆に登録を解除する場合は`/u`オプションを付けて実行してください。

#### 開発時のヒント
- 開発は仮想マシンまたは専用のPCで行うことを推奨します。IMEがクラッシュするとWindowsがフリーズする可能性があります。
- IMEを解除する際、IMEを使用中のアプリケーション（メモ帳など）を終了しないと、解除できないことがあります。

### VMを使った開発

Windows IME はホスト環境への影響が大きいため、VirtualBox 上にビルド用 VM と検証用 VM を用意して開発することを推奨します。

- ビルド用 VM: Rust / Swift for Windows / Node.js / Inno Setup など、ビルドに必要なツールをインストールします。
- 検証用 VM: インストーラーを実行し、IME の登録・入力・設定画面などを確認します。

VM 操作は `python3 scripts/vm.py` を入口にします。VM の識別子、snapshot、SSH 接続先、Windows ユーザー、鍵、VirtualBox のパスは、`scripts/vm-config.example.json` を参考に無視対象の `.local/vm.json` へ設定してください。実際の環境値は公開ファイルへ記載しません。詳細は [VM 運用手順](docs/vm-operations.md) を参照してください。

代表的な実行例:

```sh
# ビルド用 VM でインストーラーを作成
python3 scripts/vm.py --profile build build <branch>

# ビルド用 VM で client の composition 関連 test を実行
python3 scripts/vm.py --profile build test <branch> composition skip

# 検証用 VM にインストーラーをサイレントインストール
python3 scripts/vm.py --profile manual stage <exact-installer-path>

# ネイティブ UI を確認してからベースへ復元して終了
python3 scripts/vm.py --profile manual stage <exact-installer-path> --leave-running
python3 scripts/vm.py --profile manual exec --script <ui-probe.ps1> --interactive
python3 scripts/vm.py --profile manual handoff
```

ビルド・検証は毎回、profileに指定したベーススナップショットへ復元してから開始します。成果物・ログ・画面をホストへ回収し、終了後もベースへ復元して電源offにします。VM内の変更は使い捨てです。インストール後のUI確認は `--leave-running` から `handoff` までを一つのセッションとして継続できます。通常の検証中にVM停止・SSH切断・進捗停止が起きた場合は、長時間待ち続けず失敗を記録して強制停止・復元します。

Windows Updateやbaseline作成の保守は、`start --keep-current` / `prepare` で明示して行います。このセッションでは失敗時も現在のディスクと未解決操作を保持し、`shutdown --keep-current` / `handoff` は通常停止だけを行います。保存・復元確認後にローカルのsnapshot参照を更新します。`build` / `manual` は役割名で、VMの表示名とは別です。UUIDで設定しておけば表示名の変更で公開コードを変える必要はありません。同じVMへのコマンドは状態確認も含め順次実行し、ログと結果は `.local/logs/vm/` に保存します。

# 関連

- [azooKey/azooKey](https://github.com/azooKey/azooKey): iOS / iPadOS向けの日本語キーボードアプリ
- [7ka-Hiira/fcitx5-hazkey](https://github.com/7ka-Hiira/fcitx5-hazkey): fcitx5向けのLinux版azooKey
- [azooKey/AzookeyKanakanjiConverter](https://github.com/azooKey/AzooKeyKanaKanjiConverter): azooKeyの変換エンジン

# 参考
本プロジェクトの開発にあたり、以下のリソースを参考にしました。ありがとうございます！
- [OMAMA-Taioan/khiin-rs](https://github.com/OMAMA-Taioan/khiin-rs/tree/master/windows)
- [google/mozc](https://github.com/google/mozc/tree/master/src/win32/tip)
- [microsoft/Windows-classic-samples](https://github.com/microsoft/Windows-classic-samples/tree/main/Samples/Win7Samples/winui/input/tsf/textservice)
- [dec32/ajemi](https://github.com/dec32/ajemi)
- https://zenn.dev/mkpoli/scraps/6dc57fcd0335cf
