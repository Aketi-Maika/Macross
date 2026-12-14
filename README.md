# Macross
Made in Aketimaika Communication Radio with On-demand Speech Services

- 📖 **[使い方ガイド（はじめての方はこちら）](使い方ガイド.md)**
- [要件定義書](Macross要件定義書.md)
- [v0.1（α版・フェーズ1）](v0.1/README.md)
- [v0.2（フェーズ2: 9チャンネル・LR受聴・TTS）](v0.2/README.md)
- [v0.3（v0.2 を実サーバで検証・修正した版）](v0.3/README.md)
- [v0.4（1 ID 1 ページ・スーパーユーザー・チャンネル権限・位置情報と 3D 地図・無音録音の自動削除）](v0.4/README.md)
- [v0.5（画面の改修・録音画面・名前の変更）](v0.5/README.md)
- [v0.6（スマホ対応・GNSS ログ・16 桁 ID・操作履歴・100 人の負荷試験）](v0.6/README.md)
- [v0.6.5（v0.6 を Kubernetes / OSS Showcase で動かす版: 音声の WebSocket 中継・パスワードなしのデモ入室）](v0.6.5/README.md)
- [v0.7（ヘッドホンの再生ボタンで PTT・ライセンス CPAL-1.0）](v0.7/README.md) ← 最新

## ライセンス

Macross は **[CPAL-1.0](https://opensource.org/license/cpal-1-0)（Common Public Attribution License 1.0）** で公開しています（全文は [LICENSE](LICENSE)。v0.7 から）。MPL 1.1 をもとにしたライセンスで、次の点に注意してください。

- 利用・改変・再配布はできる。改変したファイルはソースを公開する（MPL と同じくファイル単位）
- **ネットワーク越しに使わせる場合（Web サービスとして提供する場合）も配布とみなされ**、ソースの公開が必要（第 15 条）
- **帰属表示**: 画面に次の帰属情報を表示し続ける（Exhibit B。Macross では全ページの下部と、ヘッダーのロゴで表示している）
  - Copyright (c) 2025-2026 Aketi-Maika
  - Macross: Made in Aketimaika Communication Radio with On-demand Speech Services
  - https://github.com/Aketi-Maika/Macross
  - ロゴ（`v0.7/web/public/macross-logo.png`）
- 一緒に動かす他のソフト（Janus Gateway = GPL-3.0、Caddy = Apache-2.0、Grafana = AGPL-3.0、Prometheus = Apache-2.0、File Browser = Apache-2.0 など）は Macross のコードではなく、それぞれのライセンスに従う
