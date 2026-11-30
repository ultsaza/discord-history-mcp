# Discordテキスト履歴MCP

各メンバーがDiscord上で本人承認し、自分とBotの両方が閲覧できるテキスト履歴をChatGPT／Claudeなどから取得するための、独立したBotとMCPサーバーです。
個人のDiscordトークンやDiscord OAuthのクライアントシークレットは使いません。
設定で有効にした場合だけ、[distream](https://github.com/virtualCrypto-discord/distream)と同様の[ボイスチャンネル録音](#ボイスチャンネル録音任意)も使えます。

## 管理者の初期設定

1. [Discord Developer Portal](https://discord.com/developers/applications)で専用アプリとBotを作成します。Message Content Intentを有効にし、アプリの状況に応じてDiscordの承認を取得します。
2. `bot` と `applications.commands` のスコープでサーバーへ導入します。権限はまず **View Channels / Read Message History**（権限値 `66560`）だけを付与します。Administratorを持つBotは起動・履歴取得時に拒否されます。`@everyone` にAdministratorが付いているサーバーなど、どうしても避けられない場合だけ、設定に `"allow_administrator_bot": true` を追加すると起動できます（[リスク](../SECURITY.md#administrator-override)を確認してください）。各メンバー本人の権限の確認は、この設定でも変わりません。
3. `config.example.json` を `config.json` にコピーし、公開HTTPSのorigin、サーバーID、許可する正確なOAuthコールバックURLを設定します。相対パスは設定ファイルのあるディレクトリを基準に解決します。Hermes Agentのように毎回ランダムなローカルポートで待ち受けるクライアント（RFC 8252）には、ポート番号を書かない `http://127.0.0.1/callback` を追加します。パスが完全に一致する場合だけ、任意のポートを受け付けます。
4. Botトークンを `secrets/bot-token` に保存します。`secrets` ディレクトリの権限は700、ファイルは600にします。
5. Python 3.12以上と[uv](https://docs.astral.sh/uv/)で起動します。

```sh
uv sync --locked
uv run discord-history-mcp --config config.json check
uv run discord-history-mcp --config config.json serve
```

6. `127.0.0.1:19230` をHTTPSリバースプロキシで公開します。[コンテナとTailscale Funnelの配置手順](deployment.md)を参照してください。Funnel経由の利用者はtailnet参加やTailscaleの導入が不要です。

公開する場合は専用ユーザー・コンテナなどで実行環境を分離してください。[セキュリティ上の前提と残るリスク](../SECURITY.md)も確認してください。

## メンバーの接続

1. ChatGPT／Claudeのブラウザ版に `https://公開ホスト/mcp` をMCP接続先として追加し、OAuth認証を開始します。登録方式を選べる場合は自動登録／DCRを選びます。
2. 認証ページに表示された `/mcp code:認証コード` を対象のDiscordサーバー内で実行します。
3. 自分にだけ表示されるBotの返信で接続元と戻り先を確認し、**Allow history access** を押します。
4. 開いたままの認証ページが接続元へ戻ると利用できます。別のメンバーは、自分のDiscordアカウントで同じ操作を行います。

`/mcp` は接続案内、`/mcp action:revoke` は本人の、そのサーバーへの全接続の解除です。
認証コードは10分、アクセストークンは1時間、接続の許可は30日で失効します。すでにAI側へ渡った会話の回収はできません。

## 取得できるもの

- `whoami`: 接続した本人とサーバーの確認
- `list_channels`: 閲覧可能なテキスト・告知・フォーラム等
- `list_threads`: 指定チャンネルのアクティブスレッド
- `get_messages`: 履歴を1～100件ずつ取得。古い順で、前後のページを取得可能
- `search_messages`: 指定チャンネル内の最大500件を文字列検索。全履歴検索ではなく走査範囲を返す

DM、ボイス・ステージチャンネル内のテキストは対象外です。アーカイブ済みスレッドはID指定で取得できますが、一覧取得はアクティブなものだけです。非公開スレッドは本人とBotに所属またはManage Threads権限が必要です。

## ボイスチャンネル録音（任意）

同じBotで、distreamと同じようにボイスチャンネルの全参加者の音声を録音できます。途中から参加した人や、複数人が同時に話した音声も保存します。
録音ファイルはBotを動かしているマシンにだけ保存し、MCPのツールからは取得できません。

| コマンド | 動作 |
| --- | --- |
| `/record start` | 実行した**本人がいる**ボイスチャンネルにBotが参加し、録音を始めます。チャンネルの全員が録音開始に気付けるよう、返信は公開されます。 |
| `/record stop` | 録音を保存して退出します。サーバーのメンバーなら誰でも停止できます。 |
| `/record status` | 録音中のチャンネルを確認します（本人にだけ表示）。 |

録音できるのは1サーバーにつき同時に1チャンネルです。次の場合も録音を終了し、それまでの音声を保存します。

- Bot以外の参加者がいない状態が `idle_stop_seconds` 秒（既定300秒、`0` で無効）続いたとき
- Botが別のチャンネルへ移動された、または切断されたとき（移動先では録音しません）
- 音声接続が切れたとき、サービスを停止・再起動したとき

### 有効にする手順

1. Rust 1.90以上、Cのビルド環境、libopusを用意し、録音用の補助プロセスをビルドします。Ubuntuでは `sudo apt install build-essential cmake pkg-config libopus-dev`、macOSでは `brew install opus` を実行してから次を実行します。Dockerイメージには最初から含まれています。

   ```sh
   cargo build --release --locked --manifest-path recorder/Cargo.toml
   ```

2. `config.json` に `recording` を追加して再起動します。相対パスは設定ファイルのあるディレクトリが基準です。

   ```json
   "recording": {
     "recorder_executable": "recorder/target/release/discord-history-recorder",
     "directory": "recordings",
     "idle_stop_seconds": 300
   }
   ```

3. Botにボイスチャンネルの **接続（Connect）** 権限を追加します。録音を有効にすると `invite-url` が表示する権限値は `1115136` になります。Botをサーバー側でスピーカーミュート（耳のアイコン）にしないでください。
4. 録音を始められる人を限定したい場合は、**サーバー設定 → 連携サービス** で `/record` を使えるロールやチャンネルを制限します。

録音する前に参加者へ知らせ、録音に関する方針と法令を守ってください。詳しくは[セキュリティ上の前提](../SECURITY.md#voice-recording)を参照してください。

### 保存先と形式

```text
recordings/<サーバーID>/<開始時刻（ナノ秒）>/
├── mixed_0001.wav                    # 全参加者の音声をミックス
├── speaker_0001_ssrc_12345_0001.wav  # 話者（音声ストリーム）別。ミックスと時間軸がそろっています
└── manifest.json                     # 話者のDiscordユーザーID、録音時間、状態、終了理由
```

音声は48 kHz・16 bit・モノラルのPCM WAVです。録音中に順次書き込み、WAVヘッダーを1秒ごとに更新するので、録音途中でも再生できます。
WAVの4 GiB制限を避けるため1時間ごとにファイルを分割します。ミックスは約346 MB/時、話者別ファイルも最大でそれぞれ同程度のサイズになります。

PythonのサービスがDiscordとの接続を受け持ち、補助プロセスには通話ごとの音声接続情報だけを渡します。補助プロセスは[Songbird](https://github.com/serenity-rs/songbird)でDiscordの音声暗号化（DAVE）に対応し、Botトークンは受け取りません。

## 開発・検証

```sh
uv sync --locked --group dev
uv run ruff check src tests
uv run ruff format --check src tests
uv run pytest -q
uv build
# 録音用の補助プロセス
cd recorder
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

テストは架空のDiscordデータとローカルHTTPで実行します。録音のテストは合成音声と、Discordの音声サーバーの代わりになるローカルのソケットを使います。実際の録音の確認には、2人以上が話すボイスチャンネルで試してください。実際のDiscordアプリやChatGPT／Claudeアカウントでの接続確認は、各配置先で別途行ってください。既存の別Botをそのまま流用すると、そのアプリのギルドコマンドとの競合が起こるため、新しい専用アプリを使ってください。
