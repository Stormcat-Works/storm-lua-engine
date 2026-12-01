# Storm Lua Engine

Stormworks: Build and Rescue の Lua（Vehicle / Addon / Component Mod）を、Rust と TypeScript / WebAssembly から実行・描画・デバッグ・最適化するための組み込みライブラリです。

[ドキュメント (docs.makkii.jp)](https://docs.makkii.jp/storm-lua-engine/index) · [Web Playground](https://www.makkii.jp/tools/stormworks/storm-lua-engine/) · [変更履歴](CHANGELOG.md) · [実行例](examples/README.md) · [GitHub Releases](https://github.com/Stormcat-Works/storm-lua-engine/releases)

## できること

| 分野 | 主な機能 |
|---|---|
| **Vehicle（マイコン Lua）** | `onTick` / `onDraw`、32ch Composite I/O、プロパティ、HTTP 要求・応答キュー、画面描画 |
| **Addon（ミッション Lua）** | イベント配送、`g_savedata` 保存・復元、メニュープロパティ、`matrix.*`、ホスト提供の `server.*` |
| **Component Mod Lua** | ライフサイクル駆動（`parse` / `tick` / `render` 等）、`component.*` / `parser.*`、ホスト提供ドメイン、`matrix.*` |
| **画面ラスタライズ** | CPU ラスタライザ、同梱 4×5 ビットマップフォント、Lua VM なしで使える描画専用 WASM（`/raster`） |
| **デバッガ** | ブレークポイント、ステップ実行、実行中の強制中断（`pausePoll`）、スタック・変数・テーブル検査、watch |
| **解析・ビルド・最適化** | 構文解析、静的診断、`require` バンドル、文字数短縮（minify）、Source Map 生成（`/compiler`） |

## クイックスタート

### TypeScript / JavaScript

```bash
npm install @stormcat-works/storm-lua-engine
```

実行用・描画用・コンパイラ用の WASM、型定義、フォントがすべて同梱されているため、利用時に Rust や Emscripten を入れる必要はありません。

```js
import { readFile } from "node:fs/promises";
import { loadRuntime } from "@stormcat-works/storm-lua-engine";

const engine = await loadRuntime({
  wasmBinary: await readFile(
    new URL("./node_modules/@stormcat-works/storm-lua-engine/dist/wasm/storm_lua_wasm.wasm", import.meta.url),
  ),
});

const vm = engine.createVehicle({ properties: { Gain: 2 } });
vm.load(`
  function onTick()
    output.setNumber(1, input.getNumber(1) * property.getNumber("Gain"))
  end
  function onDraw()
    screen.setColor(255, 255, 255)
    screen.drawText(2, 2, "OK")
  end
`);

vm.io.inputNumbers[0] = 3.5;
vm.tick();
console.log(vm.io.outputNumbers[0]); // 7

vm.draw(32, 32);
const pixels = vm.frame().copy(); // 32 * 32 * 4 RGBA Uint8Array
vm.dispose();
```

Addon は `engine.createAddon({ server })`、Component Mod は `engine.createComponent({ providers })`、描画単体は `@stormcat-works/storm-lua-engine/raster`、コンパイラは `@stormcat-works/storm-lua-engine/compiler` から利用できます。詳しい使い方は [docs.makkii.jp](https://docs.makkii.jp/storm-lua-engine/index) と [examples/](examples/README.md) を参照してください。

### Rust

必要なクレートを公開 Git タグで参照します（例：`storm-lua-microcontroller`、`storm-lua-addon`、`storm-lua-component`、`storm-screen-raster`）。

```toml
[dependencies]
storm-lua-microcontroller = { git = "https://github.com/Stormcat-Works/storm-lua-engine", tag = "v0.5.1" }
```

具体的な組み込み例は [conformance/examples/addon_host.rs](conformance/examples/addon_host.rs) を参照してください。

## 設計の特徴

- **ホスト主導の同期 API**: エンジン自体はタイマー・Worker・Canvas・ネットワーク通信を持ちません。`tick` / `draw` の実行タイミングやワールド状態、地図描画（`mapProvider`）、ログ出力（`onLog`）はすべてホスト側が管理します。
- **実機互換と開発用拡張の分離**: `environment: 'game'`（実ゲーム仕様に準拠）と `'extended'`（`print`、`requireLoader`、独自ホスト関数を許可）を切り替えられます。
- **自己完結した描画契約**: 746 ケースの RGBA 出力とビットマップフォントをこのリポジトリ内で検証しており、ゲーム本体や外部フォントなしで画素単位の描画を再現できます（[描画仕様](docs/specs/screen.md)）。

## 同梱しないもの

ゲーム世界の物理演算、地形データ、`server.*` や Component ドメインのワールド側実処理、HTTP クライアント、ゲームのセーブ XML 本体は含みません。これらは必要に応じてホスト側から差し込む設計です。

## リポジトリ構成

| パス | 役割 |
|---|---|
| `crates/` | Rust コアクレート群（VM・Vehicle・Addon・Component・ラスタライザ・コンパイラ・WASM アダプタ） |
| `packages/lua-engine/` | npm パッケージ `@stormcat-works/storm-lua-engine`（TypeScript SDK + 同梱 WASM） |
| `app/` | 公開 SDK で動作する確認用 Web / CLI Playground（[起動と操作](app/README.md)） |
| `docs/specs/` | コードと同期して管理する仕様・契約ドキュメント（[一覧](docs/README.md)） |
| `examples/` | Node / CommonJS / ブラウザなどの独立した実行例（[一覧](examples/README.md)） |

## 開発・ライセンス

- ビルド・テスト手順: [CONTRIBUTING.md](CONTRIBUTING.md)
- 内部アーキテクチャ: [docs/design/architecture.md](docs/design/architecture.md)
- 検証記録・未実装項目: [docs/verification/repository.md](docs/verification/repository.md) / [TASKS.md](TASKS.md)

MIT License。描画参照元や依存ライブラリの権利表示は [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) にまとめています。本プロジェクトは Stormworks および Geometa とは独立したコミュニティプロジェクトです。
