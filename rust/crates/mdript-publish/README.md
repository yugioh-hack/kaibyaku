# mdript-publish

配布者の PC で、検証済みのマスター画像から署名付き照合データを作るツールです。コマンドは `rust/` で実行できます。

```powershell
cargo run --release -p mdript-publish -- keygen --out <鍵の保管フォルダ>
cargo run --release -p mdript-publish -- publish `
  --cards <yugioh_cards.json> --images <master_images> --history <download_history.json> `
  --base <card_hashes.json> --out <card_hashes.signed> --key <ed25519.pk8> --cache <cache.json> `
  --initial --dry-run
```

`keygen` は既存の鍵を上書きせず、公開鍵の16進数を表示します。秘密鍵 `ed25519.pk8` はアクセスを制限した場所に保管します。アプリを有効にするには、公開鍵だけを `../mdript-core/src/signed_hashes.rs` の `TRUSTED_KEYS` に設定してビルドします。信頼する鍵は常用と予備の最大2本です。

英語版を含める場合は `--cards-en <yugioh_cards_en_only.json> --images-en <master_images_en>` を追加します。日本語版の画像は取得履歴でカードIDに対応付け、全画像が記録済みでサイズと更新時刻が一致するカードを使います。初回は未作成のファイルを `--out` に指定して `--initial` を付けます。次回からは前回の出力を `--out` に指定し、`--initial` を外します。前回の出力は署名を検証して読み込みます。アプリに公開鍵を設定した後は、設定済みの公開鍵に対応する秘密鍵で署名してください。

見本は既存カードの日本語版画像から最大200枚を再計算し、95%以上の完全一致を求めます。追加上限は `--max-new-cards 300` と `--max-new-hashes-existing 200` です。`--allow-large` は件数上限を解除します。`--dry-run` は出力とキャッシュを書き換えず、追加候補の件数と現在の更新番号を表示します。追加がなければ出力とキャッシュを保持します。

成功時は標準出力の最後に JSON の要約が出ます。`excluded` は別のカードと近すぎて除外した画像の件数です。最初の出力は更新番号 1 です。失敗時は終了コード 1 です。同時書き込みの防止に出力とキャッシュの隣に `.lock` ファイルが残ります。配信対象は生成した `card_hashes.signed` です。
