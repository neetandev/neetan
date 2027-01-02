/**
 * Language support of the website. Picks the active language, applies its
 * texts to the marked elements of the page and connects the flag buttons of
 * the header.
 *
 * `data-text="key"` sets the text content of an element, `data-html="key"`
 * sets the markup of a text with links, code or spans, and
 * `data-text-<attribute>` sets one of the attributes in `TEXT_ATTRIBUTES`. The
 * English texts of the marked elements come from the page itself. `TEXTS`
 * holds the English texts of the scripts and the Japanese texts of both. A
 * text with a count has one key for each plural category of a language, for
 * example `games.one` and `games.other`.
 *
 * The page starts with the class `language-pending` on its root element. The
 * style sheet hides the page while the class is set. The module removes it
 * after the texts of the active language are in place.
 */

/** The languages of the website. The pages are written in the first one. */
export const LANGUAGES = ["en", "ja"];

/** The local storage key of the language a visitor chose with a flag. */
const STORAGE_KEY = "neetan.language";

/** The class of the root element that hides the page until the texts apply. */
const PENDING_CLASS = "language-pending";

/** The attributes that a `data-text-<attribute>` mark sets. */
const TEXT_ATTRIBUTES = [
  "alt",
  "aria-label",
  "content",
  "placeholder",
  "src",
  "title",
];

/** The pattern of a placeholder such as `{version}` in a text. */
const PLACEHOLDER_PATTERN = /\{(\w+)\}/g;

/** The texts of each language by key. */
const TEXTS = {
  en: {
    "landing.download.release":
      "Latest release {version}, published on {date}. ",
    "landing.download.asset": "{name}, {size}",

    "compatibility.generated": "Last updated on {date}.",
    "compatibility.loading": "Loading the games",
    "compatibility.count.one": "{shown} of {count} game",
    "compatibility.count.other": "{shown} of {count} games",
    "compatibility.show.one": "Show {count} game",
    "compatibility.show.other": "Show {count} games",
    "compatibility.optionCount.one": " game",
    "compatibility.optionCount.other": " games",
    "compatibility.filters.toggle": "Filters",
    "compatibility.filters.toggleCount": "Filters ({count})",
    "compatibility.find.placeholder": "Find a {item}",
    "compatibility.find.label": "Find a {item} in the list",
    "compatibility.empty": "No game matches the search and the filters.",
    "compatibility.noGames": "No games loaded",
    "compatibility.error.status": "The server answered with status {status}.",
    "compatibility.error.decompression":
      "This browser cannot decompress the data. Use a current version of Firefox, Chrome, Edge or Safari.",
    "compatibility.error.format": "The data has an unknown format.",
    "compatibility.error.other": "{message}",

    "compatibility.column.title": "Title",
    "compatibility.column.system": "System",
    "compatibility.column.status": "Status",

    "compatibility.facet.system": "System",
    "compatibility.facet.system.item": "system",
    "compatibility.facet.machine": "Machine",
    "compatibility.facet.machine.item": "machine",
    "compatibility.facet.status": "Status",
    "compatibility.facet.status.item": "status",
    "compatibility.facet.environment": "Environment",
    "compatibility.facet.environment.item": "environment",
    "compatibility.facet.version": "Since version",
    "compatibility.facet.version.item": "version",
    "compatibility.facet.developer": "Developer",
    "compatibility.facet.developer.item": "developer",
    "compatibility.facet.publisher": "Publisher",
    "compatibility.facet.publisher.item": "publisher",
    "compatibility.facet.genre": "Genre",
    "compatibility.facet.genre.item": "genre",
    "compatibility.facet.cpu-mode": "CPU mode",
    "compatibility.facet.cpu-mode.item": "cpu mode",
    "compatibility.facet.boot-mode": "Boot mode",
    "compatibility.facet.boot-mode.item": "boot mode",
    "compatibility.facet.feature": "Features",
    "compatibility.facet.feature.item": "feature",

    "compatibility.detail.machine": "Machine",
    "compatibility.detail.cpuMode": "CPU mode",
    "compatibility.detail.bootMode": "Boot mode",
    "compatibility.detail.year": "Year",
    "compatibility.detail.developer": "Developer",
    "compatibility.detail.publisher": "Publisher",
    "compatibility.detail.genre": "Genre",
    "compatibility.detail.version": "Since version",
    "compatibility.detail.environments": "Environments",
    "compatibility.detail.features": "Features",
    "compatibility.detail.notes": "Notes",

    "compatibility.status.working": "Working",
    "compatibility.status.issues": "Issues",
    "compatibility.status.broken": "Broken",
    "compatibility.status.untested": "Untested",
    "compatibility.status.na": "n/a",
    "compatibility.environment.rom-bios": "ROM BIOS",
    "compatibility.environment.hle-bios": "HLE BIOS",
    "compatibility.environment.hle-os": "HLE OS",
    "compatibility.environmentStatus": "{environment}: {status}",
    "compatibility.listSeparator": ", ",
    "compatibility.cpuMode.low": "Low",
    "compatibility.cpuMode.high": "High",
  },
  ja: {
    "header.skip": "メインコンテンツへ移動",
    "header.navigation": "メイン",
    "header.demo": "デモ",
    "header.compatibility": "互換性",
    "header.documentation": "ドキュメント",
    "header.language": "言語",

    "footer.license": "ライセンス",
    "footer.licenseText":
      'Neetanのソースコードは<a class="cds--link cds--link--inline" href="https://opensource.org/license/bsd-3-clause">3条項BSD</a>ライセンスで公開しています。リリースバイナリにはSC-55とMT-32のエミュレーションが含まれており、<a class="cds--link cds--link--inline" href="https://www.gnu.org/licenses/old-licenses/gpl-2.0.html">GPL 2.0以降</a>のライセンスで提供しています。各コンポーネントのライセンスは<a class="cds--link cds--link--inline" href="https://github.com/neetandev/neetan#license">README</a>（英語）に記載しています。',
    "footer.logo":
      'ロゴとアイコンの制作は<a class="cds--link cds--link--inline" href="https://88wawa88wawa.github.io/88wawa88wawa/">わわ</a>さんです。ライセンスは<a class="cds--link cds--link--inline" href="https://creativecommons.org/licenses/by-sa/4.0/">CC BY-SA 4.0</a>です。',
    "footer.contributing": "コントリビューション",
    "footer.contributingText":
      '互換性の報告、バグ報告、Pull Requestを歓迎します。IssueとPull Requestは日本語でも英語でも受け付けています。詳しくは<a class="cds--link cds--link--inline" href="https://github.com/neetandev/neetan/blob/master/CONTRIBUTING.md">CONTRIBUTING.md</a>（英語）をご覧ください。',

    "landing.title": "Neetan：日本のレトロパソコンのエミュレーター",
    "landing.description":
      "Neetanは、1980年代から1990年代に日本で親しまれたパソコンのエミュレーターです。PC-98、PC-88VA、PC-88、PC-6000、MSX、FM Towns、FM-7、X68000、X1、PC/ATに対応しています。",
    "landing.hero.lead":
      "Neetanは、1980年代から1990年代に日本で親しまれたパソコンのエミュレーターです。",
    "landing.hero.systems":
      '<strong>対応システム：</strong><span class="hero__system">NEC PC-9801 / PC-9821</span>、<span class="hero__system">NEC PC-88VA2</span>、<span class="hero__system">NEC PC-8001 / PC-8801</span>、<span class="hero__system">NEC PC-6001 / PC-6601</span>、<span class="hero__system">MSX / MSX2 / MSX2+</span>、<span class="hero__system">Fujitsu FM Towns</span>、<span class="hero__system">Fujitsu FM-7 / FM-77AV</span>、<span class="hero__system">Sharp X68000</span>、<span class="hero__system">Sharp X1</span>、<span class="hero__system">IBM PC/AT (DOS/V)</span>',
    "landing.hero.download": "ダウンロード",
    "landing.hero.demo": "ブラウザーで試す",
    "landing.hero.demoNote":
      "デモではPC-98が動作します。WebGPU対応のブラウザーが必要です。",
    "landing.hero.logo":
      "Neetanのロゴ：ベージュのパソコンの横で、長い茶色の髪の女の子が手を振っています。その下にピンク色の文字で「neetan」とあります。",

    "landing.download.title": "ダウンロード",
    "landing.download.release": "最新リリースは{version}です（{date}公開）。",
    "landing.download.notes": "リリースノート",
    "landing.download.fallback":
      '最新リリースは<a class="cds--link cds--link--inline" href="https://github.com/neetandev/neetan/releases/latest">リリースページ</a>からダウンロードできます。',
    "landing.download.windows": "リリースページのZIPアーカイブ",
    "landing.download.linux": "リリースページのAppImage入りZIPアーカイブ",
    "landing.download.asset": "{name}（{size}）",
    "landing.download.all": "すべてのリリース",
    "landing.start.title": "使い方",
    "landing.start.unpack":
      "アーカイブを展開してください。アーカイブの中身は、設定ファイル<code>neetan.conf</code>、ゲームファイル用の<code>config/</code>、ROMセット用の<code>roms/</code>がそろったポータブル版です。",
    "landing.start.roms":
      'ROMセットを<code>roms/</code>の下の各フォルダーにコピーしてください。各セットのファイルは<a class="cds--link cds--link--inline" href="https://github.com/neetandev/neetan/blob/master/doc/roms.md">ROMのページ</a>（英語）に記載しています。PC-98、FM Towns、PC/ATはROMファイルなしで動作します。',
    "landing.start.launch":
      "<code>neetan</code>を起動すると、ゲームマネージャーが開きます。システムごとのライブラリにゲームを追加して起動してください。ゲームデータは<code>games/</code>という名前のフォルダーにまとめて置くことをおすすめします。",

    "landing.systems.title": "対応システム",
    "landing.systems.intro":
      "NeetanにはROMファイルは含まれていません。PC-98、FM Towns、PC/ATは内蔵のHLE BIOSで動作するため、ROMファイルは不要です。そのほかのシステムには、実機から吸い出したROMセットが必要です。PC-98はMS-DOS互換のDOSを内蔵しているので、OSも必要ありません。各システムのドキュメントは英語です。",
    "landing.systems.noRoms": "ROMファイル不要",
    "landing.systems.romSet": "ROMセットが必要",
    "landing.systems.compatibility": "互換性",
    "landing.systems.documentation": "ドキュメント",
    "landing.systems.models.pc98":
      '<span class="system__model">PC-9801F</span>、<span class="system__model">PC-9801VM</span>、<span class="system__model">PC-9801VX</span>、<span class="system__model">PC-9801RS</span>、<span class="system__model">PC-9801RA</span>、<span class="system__model">PC-9821AS</span>、<span class="system__model">PC-9821AP</span>',
    "landing.systems.models.pc88va":
      'V30とSGPブリッターを搭載した<span class="system__model">PC-88VA2</span>',
    "landing.systems.models.pc88":
      '<span class="system__model">PC-8801MC</span>（<span class="system__model">PC-8001</span>系の起動モードを含む）',
    "landing.systems.models.pc6000":
      '<span class="system__model">PC-6001</span>、<span class="system__model">PC-6001mkII</span>、<span class="system__model">PC-6601</span>、<span class="system__model">PC-6001mkIISR</span>、<span class="system__model">PC-6601SR</span>',
    "landing.systems.models.msx":
      '<span class="system__model">Sony HB-201</span>、<span class="system__model">HB-F1XD</span>、<span class="system__model">HB-F1XDJ</span>',
    "landing.systems.models.towns":
      '<span class="system__model">FM Towns</span>、<span class="system__model">FM Towns II CX</span>、<span class="system__model">FM Towns II MX</span>',
    "landing.systems.models.fm7":
      '<span class="system__model">FM-7</span>、<span class="system__model">FM-77AV</span>',
    "landing.systems.models.x68k":
      '<span class="system__model">X68000</span>、<span class="system__model">X68000 SUPER</span>、<span class="system__model">X68000 XVI</span>',
    "landing.systems.models.x1":
      '<span class="system__model">X1</span>、<span class="system__model">X1 turbo</span>',
    "landing.systems.models.at":
      '<span class="system__model">i486DX2-50</span>、<span class="system__model">i486DX2-66</span>（CS4031チップセット、<span class="system__model">Tseng ET4000</span> SVGAカード）',
    "landing.systems.of.pc98": "（PC-9801 / PC-9821）",
    "landing.systems.of.pc88va": "（PC-88VA2）",
    "landing.systems.of.pc88": "（PC-8001 / PC-8801）",
    "landing.systems.of.pc6000": "（PC-6001 / PC-6601）",
    "landing.systems.of.msx": "（MSX）",
    "landing.systems.of.towns": "（FM Towns）",
    "landing.systems.of.fm7": "（FM-7 / FM-77AV）",
    "landing.systems.of.x68k": "（X68000）",
    "landing.systems.of.x1": "（X1）",
    "landing.systems.of.at": "（PC/AT）",

    "landing.features.title": "主な機能",
    "landing.features.manager":
      "システムごとのライブラリを備えたゲームマネージャー",
    "landing.features.dos":
      "PC-98向けに、EMS、XMS、MSCDEXドライバー付きのMS-DOS互換DOSを内蔵",
    "landing.features.states":
      "実行中の状態をすばやく保存・復元できるステートセーブ",
    "landing.features.display":
      "CRT効果、ドット絵向けのスケーリング、4:3と正方形ピクセルから選べるアスペクト比",
    "landing.features.fm": "ヤマハのFM音源（OPN、OPNA、OPM、OPL、SSG）",
    "landing.features.midi": "MIDI音源Roland MT-32とSC-55のエミュレーション",
    "landing.features.languages":
      "英語、日本語、ドイツ語、フランス語、スペイン語、簡体字中国語、繁体字中国語のユーザーインターフェース",
    "landing.features.extractor":
      "テキスト抽出：PC-98の画面に表示された日本語テキストをクリップボードへコピー（翻訳ツールなどに利用できます）",
    "landing.features.images":
      "ディスクイメージの作成、ハードディスクイメージの変換、FATイメージへのファイルのコピーを行うコマンド",
    "landing.features.automation":
      "エミュレートしたマシンをR7RS Schemeスクリプトで操作するヘッドレスフロントエンド<code>neetan-auto</code>",
    "landing.features.screenshot":
      "Neetanのゲームマネージャー：左にシステムとゲーム数、右にPC-98のライブラリがあります。ゲームの一覧にはタイトル、原題、開発元、発売年が並んでいます。",
    "landing.features.caption": "PC-98のライブラリを表示したゲームマネージャー",
    "landing.features.screenshotSource": "assets/01-Manager-ja.png",

    "compatibility.title": "ゲームの互換性 - Neetan",
    "compatibility.description":
      "日本のパソコンのエミュレーターNeetanで検証したゲームの一覧です。システムごとの互換性を検索できます。",
    "compatibility.heading": "ゲームの互換性",
    "compatibility.lead":
      'Neetanで検証したゲームの互換性の一覧です。一覧にないゲームでも動作する可能性は十分にあります。互換性の報告を歓迎します。詳しくは<a class="cds--link cds--link--inline" href="https://github.com/neetandev/neetan/blob/master/CONTRIBUTING.md">CONTRIBUTING.md</a>（英語）をご覧ください。',
    "compatibility.generated": "最終更新日：{date}",
    "compatibility.search.label": "ゲームを検索",
    "compatibility.search.placeholder":
      "タイトル、開発元、発売元、ジャンル、メモで検索",
    "compatibility.search.clear": "検索をクリア",
    "compatibility.loading": "ゲームを読み込んでいます",
    "compatibility.count.other": "ゲーム{count}本中{shown}本",
    "compatibility.show.other": "ゲーム{count}本を表示",
    "compatibility.showAll": "ゲームを表示",
    "compatibility.optionCount.other": "本",
    "compatibility.filters.title": "絞り込み",
    "compatibility.filters.toggle": "絞り込み",
    "compatibility.filters.toggleCount": "絞り込み（{count}）",
    "compatibility.filters.clear": "絞り込みをクリア",
    "compatibility.filters.close": "絞り込みを閉じる",
    "compatibility.find.placeholder": "{item}を検索",
    "compatibility.find.label": "一覧から{item}を検索",
    "compatibility.year": "発売年",
    "compatibility.year.from": "から",
    "compatibility.year.to": "まで",
    "compatibility.empty": "検索と絞り込みの条件に合うゲームがありません。",
    "compatibility.noGames": "ゲームを読み込めませんでした",
    "compatibility.caption": "ゲームとその互換性",
    "compatibility.error.title": "互換性データを読み込めませんでした。",
    "compatibility.error.status": "サーバーがステータス{status}を返しました。",
    "compatibility.error.decompression":
      "このブラウザーはデータを展開できません。最新版のFirefox、Chrome、Edge、Safariをお使いください。",
    "compatibility.error.format": "データの形式が不明です。",
    "compatibility.error.other": "エラー：{message}",

    "compatibility.column.title": "タイトル",
    "compatibility.column.system": "システム",
    "compatibility.column.status": "動作状況",

    "compatibility.facet.system": "システム",
    "compatibility.facet.system.item": "システム",
    "compatibility.facet.machine": "機種",
    "compatibility.facet.machine.item": "機種",
    "compatibility.facet.status": "動作状況",
    "compatibility.facet.status.item": "動作状況",
    "compatibility.facet.environment": "実行環境",
    "compatibility.facet.environment.item": "実行環境",
    "compatibility.facet.version": "検証バージョン",
    "compatibility.facet.version.item": "検証バージョン",
    "compatibility.facet.developer": "開発元",
    "compatibility.facet.developer.item": "開発元",
    "compatibility.facet.publisher": "発売元",
    "compatibility.facet.publisher.item": "発売元",
    "compatibility.facet.genre": "ジャンル",
    "compatibility.facet.genre.item": "ジャンル",
    "compatibility.facet.cpu-mode": "CPUモード",
    "compatibility.facet.cpu-mode.item": "CPUモード",
    "compatibility.facet.boot-mode": "起動モード",
    "compatibility.facet.boot-mode.item": "起動モード",
    "compatibility.facet.feature": "対応機能",
    "compatibility.facet.feature.item": "機能",

    "compatibility.detail.machine": "機種",
    "compatibility.detail.cpuMode": "CPUモード",
    "compatibility.detail.bootMode": "起動モード",
    "compatibility.detail.year": "発売年",
    "compatibility.detail.developer": "開発元",
    "compatibility.detail.publisher": "発売元",
    "compatibility.detail.genre": "ジャンル",
    "compatibility.detail.version": "検証バージョン",
    "compatibility.detail.environments": "実行環境",
    "compatibility.detail.features": "対応機能",
    "compatibility.detail.notes": "メモ",

    "compatibility.status.working": "正常動作",
    "compatibility.status.issues": "問題あり",
    "compatibility.status.broken": "動作不可",
    "compatibility.status.untested": "未検証",
    "compatibility.status.na": "対象外",
    "compatibility.environment.rom-bios": "実機BIOS",
    "compatibility.environment.hle-bios": "HLE BIOS",
    "compatibility.environment.hle-os": "HLE OS",
    "compatibility.environmentStatus": "{environment}：{status}",
    "compatibility.listSeparator": "、",
    "compatibility.cpuMode.low": "低速（low）",
    "compatibility.cpuMode.high": "高速（high）",

    "compatibility.legend.title": "動作状況の凡例",
    "compatibility.legend.working": "既知の問題なく動作し、プレイできます。",
    "compatibility.legend.issues":
      "動作しますが、画面や音がおかしいなどの既知の問題があります。",
    "compatibility.legend.broken": "起動しないか、プレイできません。",
    "compatibility.legend.untested": "Neetanではまだ検証していません。",
    "compatibility.legend.na": "この実行環境はゲームに該当しません。",
    "compatibility.legend.report":
      'Neetanでのゲームの動作状況をぜひお知らせください。GitHub Discussionsの<a class="cds--link cds--link--inline" href="https://github.com/neetandev/neetan/discussions/categories/game-compatibility">Game compatibility</a>カテゴリー（英語）に気軽に投稿できます。',
  },
};

/** The plural rules of each language, created on first use. */
const pluralRules = new Map();

/** The functions that run after each change of the language. */
const listeners = [];

/** The active language. */
let activeLanguage = LANGUAGES[0];

/** Returns the language stored by a flag click, or undefined. */
function storedLanguage() {
  try {
    const value = localStorage.getItem(STORAGE_KEY);
    return LANGUAGES.includes(value) ? value : undefined;
  } catch {
    return undefined;
  }
}

/** Stores `language` as the choice of the visitor. */
function storeLanguage(language) {
  try {
    localStorage.setItem(STORAGE_KEY, language);
  } catch {
    // A browser without storage keeps the choice for this page only.
  }
}

/** Returns "ja" for a browser that prefers Japanese and "en" otherwise. */
function browserLanguage() {
  const preferred = navigator.languages?.[0] ?? navigator.language ?? "";
  return preferred.toLowerCase().startsWith("ja") ? "ja" : "en";
}

/** Returns the language of a visitor: the stored choice or the browser's. */
function initialLanguage() {
  return storedLanguage() ?? browserLanguage();
}

/** Returns the active language, "en" or "ja". */
export function language() {
  return activeLanguage;
}

/**
 * Returns the text of `key` in `textLanguage`, by default the active
 * language, with its placeholders replaced by `values`. A missing text falls
 * back to English, then to the key.
 */
export function text(key, values = {}, textLanguage = activeLanguage) {
  const template = TEXTS[textLanguage][key] ?? TEXTS.en[key] ?? key;
  return template.replace(
    PLACEHOLDER_PATTERN,
    (placeholder, name) => name in values ? String(values[name]) : placeholder,
  );
}

/**
 * Returns the text of `key` for `count` in the active language. The key gets
 * the plural category of the count as its last part. A language without that
 * category uses `other`. The placeholder `{count}` holds the count.
 */
export function pluralText(key, count, values = {}) {
  if (!pluralRules.has(activeLanguage)) {
    pluralRules.set(activeLanguage, new Intl.PluralRules(activeLanguage));
  }
  const category = pluralRules.get(activeLanguage).select(count);
  const categoryKey = `${key}.${category}`;
  const known = categoryKey in TEXTS[activeLanguage] || categoryKey in TEXTS.en;
  return text(known ? categoryKey : `${key}.other`, { count, ...values });
}

/**
 * Replaces the children of `element` with the text of `key`. Each
 * placeholder becomes its value in `values`, a string or a node.
 */
export function renderText(element, key, values = {}) {
  const parts = text(key).split(PLACEHOLDER_PATTERN);
  element.replaceChildren(
    ...parts.map((part, index) =>
      index % 2 === 1 ? values[part] ?? `{${part}}` : part
    ),
  );
}

/**
 * Registers `listener` to run after each change of the language. It runs
 * after the marked elements show their new texts.
 */
export function onLanguageChange(listener) {
  listeners.push(listener);
}

/** Copies the English texts of the marked elements into `TEXTS.en`. */
function collectPageTexts() {
  for (const element of document.querySelectorAll("[data-text]")) {
    TEXTS.en[element.dataset.text] ??= element.textContent;
  }
  for (const element of document.querySelectorAll("[data-html]")) {
    TEXTS.en[element.dataset.html] ??= element.innerHTML;
  }
  for (const attribute of TEXT_ATTRIBUTES) {
    for (
      const element of document.querySelectorAll(`[data-text-${attribute}]`)
    ) {
      const key = element.getAttribute(`data-text-${attribute}`);
      TEXTS.en[key] ??= element.getAttribute(attribute) ?? "";
    }
  }
}

/** Writes the texts of the active language into the marked elements. */
function applyTexts() {
  for (const element of document.querySelectorAll("[data-text]")) {
    element.textContent = text(element.dataset.text);
  }
  for (const element of document.querySelectorAll("[data-html]")) {
    element.innerHTML = text(element.dataset.html);
  }
  for (const attribute of TEXT_ATTRIBUTES) {
    for (
      const element of document.querySelectorAll(`[data-text-${attribute}]`)
    ) {
      element.setAttribute(
        attribute,
        text(element.getAttribute(`data-text-${attribute}`)),
      );
    }
  }
}

/** Marks the flag button of the active language as pressed. */
function updateButtons() {
  for (const button of document.querySelectorAll("button[data-language]")) {
    button.setAttribute(
      "aria-pressed",
      String(button.dataset.language === activeLanguage),
    );
  }
}

/** Makes `language` the active language and updates the page. */
function applyLanguage(language) {
  activeLanguage = language;
  document.documentElement.lang = language;
  applyTexts();
  updateButtons();
  for (const listener of listeners) {
    listener(language);
  }
}

/** Stores `language` as the choice of the visitor and applies it. */
export function setLanguage(language) {
  if (!LANGUAGES.includes(language)) {
    return;
  }
  storeLanguage(language);
  if (language !== activeLanguage) {
    applyLanguage(language);
  }
}

/** Connects the flag buttons to the language choice. */
function connectButtons() {
  for (const button of document.querySelectorAll("button[data-language]")) {
    button.addEventListener(
      "click",
      () => setLanguage(button.dataset.language),
    );
  }
}

collectPageTexts();
applyLanguage(initialLanguage());
connectButtons();
document.documentElement.classList.remove(PENDING_CLASS);

addEventListener("pageshow", (event) => {
  const language = storedLanguage();
  if (
    event.persisted && language !== undefined && language !== activeLanguage
  ) {
    applyLanguage(language);
  }
});
