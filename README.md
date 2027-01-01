# azooKey for Windows

[AzooKeyKanaKanjiConverter](https://github.com/azooKey/AzooKeyKanaKanjiConverter) を利用した Windows 版 IME です。

> [!IMPORTANT]
> このリポジトリは [fkunn1326/azooKey-Windows](https://github.com/fkunn1326/azooKey-Windows) の fork です。

> [!WARNING]
> 現在開発中のため、安定性や機能は保証できません。自己責任でご利用ください。

---

## インストール

1. [Releases](https://github.com/batao9/azooKey-Windows/releases) から `azookey-setup.exe` をダウンロードします。
2. インストーラーを実行します（管理者権限が必要です）。

インストール後は、標準ユーザーを含む各ログオンセッションで `launcher.exe`・変換サーバー・候補 UI が通常権限で自動起動します。設定変更に伴うサーバーの再起動は、操作したセッションにのみ作用します。

<details>
<summary>インストール先・データ保存先</summary>

| 種別 | パス |
| --- | --- |
| アプリ本体・IME DLL・辞書・Zenzai モデル | `{autopf}\Azookey`（通常 `C:\Program Files\Azookey`） |
| 設定・学習データ・ログ・`EngineRuntime` | `%APPDATA%\Azookey` |
| 候補 UI の WebView2 データ | `%LOCALAPPDATA%\Azookey\ui-webview` |

</details>

---

## 主な機能

- **変換・表示**：ライブ変換、ライブ変換中の読み（ルビ）表示、Zenzai によるニューラルかな漢字変換、句読点確定、再変換、デスクトップ候補のクリック選択
- **学習・辞書**：変換学習、ユーザー辞書（登録・検索・インポート・エクスポート）
- **入力カスタマイズ**：ローマ字テーブル編集、文字種ごとの半角・全角設定、英語キーボード向けショートカット
- **実験的機能**：誤入力の補正、英単語の混在変換、Jev による候補選択

---

## 操作・ショートカット

### 入力モード切替

| キー | 動作 | 備考 |
| --- | --- | --- |
| `半角/全角` | 英数・ひらがな入力を切り替え | — |
| `VK_IME_ON` (`0x16`) | ひらがな入力へ切り替え | — |
| `VK_IME_OFF` (`0x1A`) | 英数入力へ切り替え | — |
| `Ctrl + Space` / `` Alt + ` `` | 英数・ひらがな入力を切り替え | 「キーとローマ字」→「英数・かな切り替え」で設定可能 |

### 変換・編集

| キー | 動作 |
| --- | --- |
| `Ctrl + Enter` | 先頭文節のみ確定 |
| `Ctrl + ↓` | 現在の文節を確定して次の文節へ移動 |
| `Shift + ← / →` | 文節境界を前後に調整 |
| `Shift + A〜Z` | 一時英字モードで未確定入力（確定操作または `Shift` 単独押下で解除） |

### 再変換

確定済みの文字列を選択して再変換キーを押すと、候補を表示します。`Escape` で元の文字列に戻ります。

- **再変換キー**：「キーとローマ字」→「再変換」で、`Win + /`（既定）、`変換`、`Shift + 変換`、`Space`、無効から選択できます。
- **再変換中の操作**：候補の移動・確定・取消と、候補を確定してそのまま続ける文字入力に対応します。読みや文節の直接編集には対応していません。
- `Space` を割り当てた場合も、文字列が選択されていなければ通常のスペース入力として扱います。

---

## 設定ガイド

### 入力と文字

- **Windows の既定の IME**：現在の Windows で azooKey が既定の IME になっているかを確認し、既定の IME として設定できます。別の IME に戻す場合などは Windows のキーボード詳細設定も開けます。
- **文字の入力**：句読点、記号、スペース、テンキーからの入力を設定できます。
- **半角・全角**：日本語入力時の文字幅をカテゴリごとに「半角」「全角」から選べます。

### 変換と候補

- **組み込み辞書**：英単語辞書とカタカナ英語辞書を個別に有効・無効にできます。
- **確定**：「記号入力で変換を確定」を有効にすると、対象の記号を入力した時点で現在の変換結果を確定し、続けて記号を入力します。句読点、`！`、`？` を個別に選択できます。
- **候補と読みの表示**：候補を表示するタイミング、ライブ変換中の読み表示とその高さを設定できます。
- **変換学習**：学習と履歴の使用方法を選択したり、学習履歴をリセットしたりできます。

### キーとローマ字

英数・かな切り替えのショートカットと再変換キーを設定できます。「ローマ字入力」では、ローマ字テーブルを「入力 / 出力 / 次の入力」の 3 列で編集できます。

### Zenzai（ニューラルかな漢字変換）

Zenzai は文脈を利用して変換候補を生成します。設定画面で変換プロファイルを指定したり、Windows を再起動せずにバックエンドを切り替えたりできます。

| バックエンド | 要件・特徴 |
| --- | --- |
| **Vulkan** | Vulkan 対応 GPU とドライバーが必要です。通常、対応ドライバーにランタイムが含まれます。 |
| **CUDA** | NVIDIA GPU 専用です。[CUDA Toolkit 12 系](https://developer.nvidia.com/cuda-toolkit-archive) のランタイムが必要です。 |
| **CPU** | AVX 対応 CPU が必要です。対応環境では AVX2 版を自動選択します。AVX 非対応の場合は標準変換を使用します。 |

CPU では同梱の [Zenz v3.5-xsmall Q8_0](https://huggingface.co/Miwa-Keita/zenz-v3.5-xsmall-gguf)（`zenz.gguf`）を使用します。CUDA / Vulkan では右文脈に対応する [Zenz v3.2-small Q5_K_M](https://huggingface.co/Miwa-Keita/zenz-v3.2-small-gguf)（70.45 MiB）を設定画面から取得し、「保存して適用」を押してください。両モデルは Miwa-Keita 作、[CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/) です。

GPU 設定のまま更新した場合、`%APPDATA%\Azookey\models\zenz-v3.2-small.gguf`、次にインストール先直下の同名ファイルを SHA-256 で確認します。一致しない場合は設定を保持して CPU に切り替えます。ユーザー領域のモデルはアンインストール後も残ります。設定画面で削除・再取得できます。使用中のため削除できない場合は先に CPU に切り替えてください。

### ユーザー辞書

設定の「ユーザ辞書」で、読みと単語の組み合わせを最大 **1,000 件** 登録できます。一覧は 50 件ずつ表示され、検索は全件が対象です。読みと単語のどちらでも検索でき、ひらがなとカタカナ、英字の大文字と小文字を区別しません。編集後は「保存」を押すと変換に反映されます。

<details>
<summary>他の IME からのインポート／エクスポート仕様と手順</summary>

#### 移行手順

1. Microsoft IME または Google 日本語入力の辞書ツールから、単語一覧をテキストファイルに書き出します。
2. 設定の「ユーザ辞書」→「インポート」でファイルを選び、先頭の例と、追加・重複・無効・上限超過の件数を確認します。
3. 「〇件を追加」で編集中の一覧の末尾に追加し、「保存」を押します。既存の単語は上書きしません。

#### ファイル仕様

- **形式**：4 MiB 以下のタブ区切り（`.txt`、`.tsv`）またはカンマ区切り（`.csv`）。1 行 1 件で「読み・単語・品詞（任意）・コメント（任意）」の順です。取り込むのは「読み」と「単語」のみで、品詞とコメントは保持しません。CSV ではダブルクォートで囲ったカンマに対応しますが、フィールド内の改行には対応していません。
- **重複・除外**：読みのかな表記を揃えた上で、同じ読みと単語の組み合わせは重複とみなし、空欄・不正な行・上限超過分とともに除外します。
- **文字コード**：UTF-8、BOM 付き UTF-16、Shift_JIS に対応します。文字化けする場合は UTF-8 で保存し直してください。
- **エクスポート**：未保存の編集や検索で非表示の行を含む全件をタブ区切りで書き出します。MS-IME 用は BOM 付き UTF-16LE、Google 日本語入力用は UTF-8 です。品詞は「名詞」固定です。

</details>

### 変換学習の保存

変換学習を有効にすると、学習対象の確定結果は次の変換から候補の順位付けに利用されます。

<details>
<summary>学習データの保存タイミングと注意点</summary>

- 学習辞書は **最後の確定から 5 秒後**、連続入力中は **最初の未保存の確定から 60 秒後** を目安に非同期で保存します。保存中に追加された分は次回にまとめて保存します。
- 正常終了時、設定画面からの再起動時、保存先の変更時には未保存分を書き出します。保存に失敗した場合は 5 秒後に再試行します。
- 強制終了や停電、保存失敗の継続により、前回の保存以降の学習内容が失われる場合があります。

</details>

### 実験的機能

「詳細設定」→「実験的機能」で設定できます。

- **英単語の混在変換**（既定オフ）：`kyouhagoogledekensaku` を `今日はgoogleで検索` のように、入力モードを切り替えずに変換できます。`sushi` や `make` などローマ字として自然な語は日本語を優先します。大文字・小文字の保持や、英字区間の途中での文節伸縮・部分確定にも対応します。詳しくは [英単語混在変換](docs/mixed-input-conversion.md) を参照してください。
- **誤入力の補正**（既定オフ）：通常の入力候補を残しつつ、`しますた` → `しました`、`ごかくにおねがいします` → `ご確認お願いします` のような打ち間違いの補正候補を表示します。
- **Jev による候補選択**：読み・左文脈・候補を外部に送信し、既存の全文候補を並べ替えます。Jev が有効な間は Zenzai を使用しません。Windows 検索などの AppContainer では Jev を利用できません。

---

## 開発・ビルド

Windows IME のクラッシュは OS のフリーズにつながる可能性があるため、開発・検証には仮想マシン（VM）または専用 PC を推奨します。

### 必要なツール

- Git、Visual Studio の C++ ビルドツール（MSVC・Windows SDK）
- [Rust](https://www.rust-lang.org/tools/install)（rustup）と `cargo-make`。ツールチェーンと x86 ターゲットは [rust-toolchain.toml](rust-toolchain.toml) で指定しています。
- [Swift for Windows](https://www.swift.org/install/windows/)（Swift 6.1 以上、CI では 6.1.2 を使用）
- [protoc](https://protobuf.dev/installation/)
- [Node.js](https://nodejs.org/en/download/) と npm（CI では Node.js 22 を使用）
- [Inno Setup](https://jrsoftware.org/isinfo.php)（`iscc` を PATH に追加）

### ビルド手順

1. Windows の PowerShell で、辞書サブモジュールを含めてクローンし、依存関係をインストールします。

   ```powershell
   git clone --recursive https://github.com/batao9/azooKey-Windows.git
   cd azooKey-Windows
   cargo install --locked cargo-make
   npm ci --prefix frontend
   ```

2. [GitHub Actions のビルド定義](.github/workflows/actions.yml) の `env` にある URL（および対応する `*_SHA256`）から、次のランタイムとモデルを取得・検証します。配置先はリポジトリ直下からの相対パスです。Swift SDK の調整が必要な場合は、同じ定義の `Fix Swift SDK` を参照してください。

   | 取得元の変数名 | 配置先 |
   | --- | --- |
   | `LLAMA_CPU_URL` | `llama_cpu/` に展開 |
   | `LLAMA_CPU_AVX2_URL` | `llama_cpu_avx2/` に展開 |
   | `ZENZINFER_CPU_URL` | 展開後の `libzenzinfer.dll` を `llama_cpu/` に配置 |
   | `ZENZINFER_CPU_AVX2_URL` | 展開後の `libzenzinfer.dll` を `llama_cpu_avx2/` に配置 |
   | `LLAMA_CUDA_URL` | `llama_cuda/` に展開 |
   | `LLAMA_VULKAN_URL` | `llama_vulkan/` に展開 |
   | `ZENZ_MODEL_URL` | `zenz.gguf` として保存 |

3. リポジトリ直下で `llama.lib` を配置し、ビルドします。

   ```powershell
   Copy-Item .\llama_cpu\llama.lib .\server-swift\ -Force
   cargo make build --release
   ```

ビルド成果物は `build/` に出力されます。配布用インストーラーは Inno Setup で生成する `build/azookey-setup.exe` です。Tauri は設定アプリ `frontend.exe` のビルドにのみ使用し、Tauri/NSIS インストーラーは生成しません。

`cargo make build` は固定リビジョンの変換エンジンを取得し、学習辞書の非同期保存に必要な変更を適用します。SwiftPM を単独で実行する場合は、先にリポジトリ直下で `node scripts/prepare-learning-converter.mjs` を実行してください。

<details>
<summary>手動での IME 登録・起動・解除</summary>

64 ビット版 Windows で、リポジトリ直下から実行する例です。登録・解除には管理者権限のコマンドプロンプトを使用します。

```bat
:: 登録
%SystemRoot%\System32\regsvr32.exe /s "%CD%\build\azookey_windows.dll"
%SystemRoot%\SysWOW64\regsvr32.exe /s "%CD%\build\x86\azookey_windows.dll"
```

`build\launcher.exe` を通常権限で実行すると、現在のログオンセッション向けに変換サーバーと候補 UI が起動します。

登録を解除する前に、IME を使用中のアプリを終了してください。

```bat
:: 解除
%SystemRoot%\System32\regsvr32.exe /s /u "%CD%\build\azookey_windows.dll"
%SystemRoot%\SysWOW64\regsvr32.exe /s /u "%CD%\build\x86\azookey_windows.dll"
```

</details>

<details>
<summary>VM を使ったビルド・検証フロー（VirtualBox）</summary>

Linux または WSL ホストで、[設定例](scripts/vm-config.example.json) を参考に `.local/vm.json`（Git 管理外）へ VM 設定を記述します。操作には `python3 scripts/vm.py` を使います。詳細は [VM 運用手順](docs/vm-operations.md) を参照してください。

以下の `<...>` は、現在のブランチ名や実際のファイルパスに置き換えてください。

```sh
# ビルド用 VM でインストーラーを作成
python3 scripts/vm.py --profile build build <branch>

# ビルド用 VM でクライアントの composition 関連テストを実行
python3 scripts/vm.py --profile build test <branch> composition skip

# 検証用 VM にサイレントインストールして復元
python3 scripts/vm.py --profile manual stage <exact-installer-path>

# ネイティブ UI を確認する場合は、以下の 3 コマンドを 1 セッションとして実行
python3 scripts/vm.py --profile manual stage <exact-installer-path> --leave-running
python3 scripts/vm.py --profile manual exec --script <ui-probe.ps1> --interactive
python3 scripts/vm.py --profile manual handoff
```

- 通常のビルド・検証は毎回ベーススナップショットから開始し、終了後に復元・電源オフします。ログは `.local/logs/vm/` に保存されます。
- Windows Update やベースライン更新など、ディスク状態を保持する保守作業では `start --keep-current` または `prepare` で開始し、`shutdown --keep-current` または `handoff` で終了します。

</details>

---

## コミュニティ・関連リンク

### 開発を支援する

- [GitHub Sponsors (Miwa)](https://github.com/sponsors/ensan-hcl)：変換エンジンの開発者
- [Patreon (fkunn1326)](https://www.patreon.com/c/fkunn1326)：Windows 版への移植者

### 関連プロジェクト

- [azooKey/azooKey](https://github.com/azooKey/azooKey)：iOS / iPadOS 向け日本語キーボードアプリ
- [7ka-Hiira/fcitx5-hazkey](https://github.com/7ka-Hiira/fcitx5-hazkey)：fcitx5 向け Linux 版 azooKey
- [azooKey/AzooKeyKanaKanjiConverter](https://github.com/azooKey/AzooKeyKanaKanjiConverter)：azooKey の変換エンジン

### 参考リソース

- [OMAMA-Taioan/khiin-rs](https://github.com/OMAMA-Taioan/khiin-rs/tree/master/windows)
- [google/mozc](https://github.com/google/mozc/tree/master/src/win32/tip)
- [microsoft/Windows-classic-samples (TextService)](https://github.com/microsoft/Windows-classic-samples/tree/main/Samples/Win7Samples/winui/input/tsf/textservice)
- [dec32/ajemi](https://github.com/dec32/ajemi)
- [zenn.dev/mkpoli/scraps/6dc57fcd0335cf](https://zenn.dev/mkpoli/scraps/6dc57fcd0335cf)
