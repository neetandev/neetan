/**
 * Game compatibility page. Loads the gzip database of all systems, flattens
 * the games into one list and shows them in a sortable table with a search
 * field and filters. Each row opens a details row with the other fields of
 * the game. The search text, the filters and the sort order live in the URL
 * query, so a filtered view can be linked and survives a reload. The texts
 * follow the active language of the website and render again after each
 * change of the language.
 */

import {
  language,
  LANGUAGES,
  onLanguageChange,
  pluralText,
  renderText,
  text,
} from "./i18n.js";

/** The database path relative to the page. */
const DATABASE_URL = "compatibility.json.gz";

/** The first two bytes of a gzip stream. */
const GZIP_SIGNATURE = [0x1f, 0x8b];

/** The number of skeleton rows shown while the database loads. */
const SKELETON_ROWS = 8;

/** The option count from which a filter list scrolls and gets a list filter. */
const LONG_LIST_LENGTH = 10;

/** The delay in milliseconds before a search input applies. */
const SEARCH_DELAY = 150;

/** The delay in milliseconds before the state reaches the URL. */
const URL_WRITE_DELAY = 150;

/** The text key of the message of a database with an unknown shape. */
const FORMAT_ERROR = "compatibility.error.format";

/** The game keys that hold a string. */
const GAME_TEXT_KEYS = [
  "title",
  "title-original",
  "developer",
  "publisher",
  "genre",
  "machine",
  "cpu-mode",
  "boot-mode",
  "status",
  "version",
];

/** The media query of the wide layout, where the filters sit beside the table. */
const WIDE_LAYOUT = matchMedia("(min-width: 66rem)");

/** The delay in milliseconds before the live region announces the count. */
const ANNOUNCEMENT_DELAY = 500;

/** The compatibility states of a game in rating order. */
const STATUSES = ["working", "issues", "broken", "untested"];

/** The text keys of the display names of the states. */
const STATUS_KEYS = {
  working: "compatibility.status.working",
  issues: "compatibility.status.issues",
  broken: "compatibility.status.broken",
  untested: "compatibility.status.untested",
  "n/a": "compatibility.status.na",
};

/** The tag classes of the states. */
const STATUS_TAGS = {
  working: "cds--tag--green",
  issues: "cds--tag--yellow",
  broken: "cds--tag--red",
  untested: "cds--tag--gray",
  "n/a": "cds--tag--outline",
};

/** The values of the `cpu-mode` key in display order. */
const CPU_MODES = ["low", "high"];

/** The environments with a display name in the texts. */
const ENVIRONMENTS = ["rom-bios", "hle-bios", "hle-os"];

/** The display names of the features that differ from the upper-case value. */
const FEATURE_LABELS = {
  mt32: "MT-32",
  sc55: "SC-55",
  sc88: "SC-88",
};

/**
 * The scripts and ranges that mark a text as Japanese: kana, kanji, the CJK
 * punctuation and the full-width and half-width forms.
 */
const JAPANESE_PATTERN = new RegExp(
  "[\\p{Script=Hiragana}\\p{Script=Katakana}\\p{Script=Han}\\u3000-\\u303f\\uff00-\\uffef]",
  "u",
);

/** The collation of Japanese texts, which orders kana by the syllabary. */
const JAPANESE_COLLATOR = new Intl.Collator("ja");

/** The apostrophes the search ignores: ', U+2018 and U+2019. */
const APOSTROPHE_PATTERN = /['\u2018\u2019]/g;

/** A letter or a digit: a character that continues a word. */
const WORD_CHARACTER_PATTERN = /[\p{L}\p{N}]/u;

/**
 * The game keys with a string the search reads. The search also reads the
 * notes of every language.
 */
const SEARCH_KEYS = [
  "title",
  "title-original",
  "developer",
  "publisher",
  "genre",
];

/**
 * Returns the sort key of a title: compatibility decomposition, combining
 * marks removed, lower case. Mirrors `titleSortKey` of `site/build.ts`.
 */
function titleSortKey(title) {
  return title.normalize("NFKD").replace(/\p{M}/gu, "").toLowerCase();
}

/**
 * Compares two titles by their sort keys in UTF-16 code unit order. Equal
 * keys fall back to the code unit order of the titles. Mirrors
 * `compareTitles` of `site/build.ts`.
 */
function compareTitles(left, right) {
  const leftKey = titleSortKey(left);
  const rightKey = titleSortKey(right);
  if (leftKey !== rightKey) {
    return leftKey < rightKey ? -1 : 1;
  }
  if (left === right) {
    return 0;
  }
  return left < right ? -1 : 1;
}

/**
 * Compares two texts in the order of the active language. English texts
 * compare as titles. Japanese texts follow the Japanese collation, and equal
 * texts fall back to the title order.
 */
function compareText(left, right) {
  if (language() !== "ja") {
    return compareTitles(left, right);
  }
  return JAPANESE_COLLATOR.compare(left, right) || compareTitles(left, right);
}

/**
 * Compares two release versions of the form `YYYY.M.P` in release order.
 * Mirrors `compareVersions` of `site/build.ts`.
 */
function compareVersions(left, right) {
  const leftParts = left.split(".").map(Number);
  const rightParts = right.split(".").map(Number);
  for (let index = 0; index < 3; index++) {
    const difference = leftParts[index] - rightParts[index];
    if (difference !== 0) {
      return difference;
    }
  }
  return 0;
}

/**
 * Folds a text for the search with the title sort key and removes the
 * apostrophes, so "nobunagas" finds "Nobunaga's". The compatibility
 * decomposition of the key also folds full-width Latin letters and
 * half-width katakana to their common forms. Other punctuation stays.
 */
function searchKey(text) {
  return titleSortKey(text).replace(APOSTROPHE_PATTERN, "");
}

/**
 * Returns the words of a search query as folded tokens. A token with
 * Japanese characters matches anywhere, any other token only at the start of
 * a word.
 */
function searchTokens(query) {
  return query.split(/\s+/u).map(searchKey).filter((token) => token.length > 0)
    .map((text) => ({ text, anywhere: isJapanese(text) }));
}

/**
 * Returns whether a folded text holds a token. A word token needs a start of
 * the text, a character other than a letter or a digit, or a Japanese
 * character in front of it.
 */
function matchesToken(text, token) {
  let index = text.indexOf(token.text);
  if (token.anywhere) {
    return index !== -1;
  }
  while (index !== -1) {
    const previous = text[index - 1];
    if (
      index === 0 || !WORD_CHARACTER_PATTERN.test(previous) ||
      isJapanese(previous)
    ) {
      return true;
    }
    index = text.indexOf(token.text, index + 1);
  }
  return false;
}

/** Returns whether a text holds Japanese characters. */
function isJapanese(text) {
  return JAPANESE_PATTERN.test(text);
}

/** An error of the page with the text key of its message. */
class PageError extends Error {
  /** Creates the error of the text `key` with its placeholder `values`. */
  constructor(key, values = {}) {
    super(key);
    this.key = key;
    this.values = values;
  }
}

/** Returns the message of an error in the active language. */
function errorText(error) {
  if (error instanceof PageError) {
    return text(error.key, error.values);
  }
  return text("compatibility.error.other", {
    message: error instanceof Error ? error.message : String(error),
  });
}

/**
 * Marks `element` as Japanese when `content` holds Japanese characters. Other
 * content gets the English mark on a Japanese page.
 */
function markLanguage(element, content) {
  if (isJapanese(content)) {
    element.lang = "ja";
  } else if (language() === "ja") {
    element.lang = "en";
  } else {
    element.removeAttribute("lang");
  }
}

/** Returns the display name of a state in `textLanguage`. */
function statusLabel(status, textLanguage = language()) {
  return status in STATUS_KEYS
    ? text(STATUS_KEYS[status], {}, textLanguage)
    : status;
}

/** Returns the display name of an environment in `textLanguage`. */
function environmentLabel(environment, textLanguage = language()) {
  return ENVIRONMENTS.includes(environment)
    ? text(`compatibility.environment.${environment}`, {}, textLanguage)
    : environment.toUpperCase().replaceAll("-", " ");
}

/** Returns the name of a genre in `textLanguage`. */
function genreLabel(genre, textLanguage = language()) {
  return model.database?.genres[genre]?.[textLanguage] ?? genre;
}

/** Returns the display name of a feature, for example "PEGC". */
function featureLabel(feature) {
  return FEATURE_LABELS[feature] ?? feature.toUpperCase();
}

/**
 * Returns the display name of a CPU mode in `textLanguage`, for example
 * "Low".
 */
function cpuModeLabel(mode, textLanguage = language()) {
  return CPU_MODES.includes(mode)
    ? text(`compatibility.cpuMode.${mode}`, {}, textLanguage)
    : mode.charAt(0).toUpperCase() + mode.slice(1);
}

/** Returns the display name of a boot mode, for example "BASIC". */
function bootModeLabel(mode) {
  return mode.toUpperCase();
}

/** Compares two values by their position in `order`. */
function compareByOrder(order, left, right) {
  return order.indexOf(left) - order.indexOf(right);
}

/** Creates an element with a class name and an optional text. */
function createElement(tagName, className, text) {
  const element = document.createElement(tagName);
  if (className) {
    element.className = className;
  }
  if (text !== undefined) {
    element.textContent = text;
  }
  return element;
}

/** Creates a status tag with its full text in the title attribute. */
function createStatusTag(status, text, small) {
  const tag = createElement(
    "span",
    `cds--tag ${STATUS_TAGS[status] ?? "cds--tag--gray"}${
      small ? " cds--tag--sm" : ""
    }`,
    text,
  );
  tag.title = text;
  return tag;
}

/**
 * The multi-select filters. `values` returns the values of a game record.
 * `options` returns all options of a facet, including values that no game has.
 * `label` returns the display name of a value in a language. `scoped` limits
 * the options to the systems in view. `group` names the container of the
 * fieldset. The texts `compatibility.facet.<id>` hold the legend and
 * `compatibility.facet.<id>.item` names one option in the list filter.
 */
const FACETS = [
  {
    id: "system",
    group: "before-year",
    values: (record) => [record.system.id],
    label: (value) =>
      model.database.systems.find((system) => system.id === value)?.name ??
        value,
    options: (database) => database.systems.map((system) => system.id),
  },
  {
    id: "machine",
    group: "before-year",
    scoped: true,
    values: (record) => record.game.machine ? [record.game.machine] : [],
    order: orderMachines,
  },
  {
    id: "status",
    group: "before-year",
    values: (record) => [record.game.status],
    label: statusLabel,
    order: (values) => STATUSES.filter((status) => values.has(status)),
  },
  {
    id: "environment",
    group: "before-year",
    scoped: true,
    values: workingEnvironments,
    label: environmentLabel,
    order: (values, database) =>
      environmentsOf(database.systems).filter((environment) =>
        values.has(environment)
      ),
  },
  {
    id: "version",
    group: "before-year",
    values: (record) => record.game.version ? [record.game.version] : [],
    order: (values) =>
      [...values].sort((left, right) => compareVersions(right, left)),
  },
  {
    id: "developer",
    group: "before-year",
    scoped: true,
    values: (record) => record.game.developer ? [record.game.developer] : [],
  },
  {
    id: "publisher",
    group: "before-year",
    scoped: true,
    values: (record) => record.game.publisher ? [record.game.publisher] : [],
  },
  {
    id: "genre",
    group: "before-year",
    scoped: true,
    values: (record) => record.game.genre ? [record.game.genre] : [],
    label: genreLabel,
  },
  {
    id: "cpu-mode",
    group: "after-year",
    scoped: true,
    values: (record) =>
      record.game["cpu-mode"] ? [record.game["cpu-mode"]] : [],
    label: cpuModeLabel,
    order: (values) => [
      ...CPU_MODES.filter((mode) => values.has(mode)),
      ...[...values].filter((mode) => !CPU_MODES.includes(mode)).sort(),
    ],
  },
  {
    id: "boot-mode",
    group: "after-year",
    scoped: true,
    values: (record) =>
      record.game["boot-mode"] ? [record.game["boot-mode"]] : [],
    label: bootModeLabel,
  },
  {
    id: "feature",
    group: "after-year",
    scoped: true,
    values: (record) => record.game.features ?? [],
    label: featureLabel,
  },
];

/**
 * The table columns. `compare` orders two records with values. `value`
 * returns undefined for a record without a value, which sorts last in both
 * directions. The text `compatibility.column.<id>` holds the label. Every
 * cell of a column carries the class `compatibility-table__column--<id>`.
 */
const COLUMNS = [
  {
    id: "title",
    value: (record) => shownTitles(record).main,
    compare: compareText,
    render: renderTitle,
  },
  {
    id: "system",
    value: (record) => record.systemIndex,
    compare: (left, right) => left - right,
    render: (cell, record) => {
      cell.textContent = record.system.shortName;
      cell.title = record.system.name;
    },
  },
  {
    id: "status",
    value: (record) => record.game.status,
    compare: (left, right) => compareByOrder(STATUSES, left, right),
    render: (cell, record) => {
      const status = record.game.status;
      cell.append(createStatusTag(status, statusLabel(status)));
    },
  },
];

/**
 * The fields of the details row in display order. `label` is the text key of
 * the label. `content` returns a text, an element or undefined for a game
 * without a value. `full` items span the whole grid row and start at its left
 * edge.
 */
const DETAIL_FIELDS = [
  {
    label: "compatibility.detail.machine",
    content: (record) => record.game.machine,
  },
  {
    label: "compatibility.detail.cpuMode",
    content: (record) =>
      record.game["cpu-mode"] && cpuModeLabel(record.game["cpu-mode"]),
  },
  {
    label: "compatibility.detail.bootMode",
    content: (record) =>
      record.game["boot-mode"] && bootModeLabel(record.game["boot-mode"]),
  },
  {
    label: "compatibility.detail.year",
    content: (record) =>
      record.game.year === undefined ? undefined : String(record.game.year),
  },
  {
    label: "compatibility.detail.developer",
    content: (record) => record.game.developer,
  },
  {
    label: "compatibility.detail.publisher",
    content: (record) => record.game.publisher,
  },
  {
    label: "compatibility.detail.genre",
    content: (record) => record.game.genre && genreLabel(record.game.genre),
  },
  {
    label: "compatibility.detail.version",
    className: "compatibility-details__version",
    content: (record) => record.game.version,
  },
  {
    label: "compatibility.detail.environments",
    full: true,
    content: renderEnvironments,
  },
  {
    label: "compatibility.detail.features",
    content: (record) => {
      const features = record.game.features ?? [];
      return features.length === 0
        ? undefined
        : features.map(featureLabel).join(text("compatibility.listSeparator"));
    },
  },
  {
    label: "compatibility.detail.notes",
    full: true,
    content: (record) =>
      record.game.notes?.[language()] ?? record.game.notes?.en,
  },
];

/** Returns the class names of the cells of a column. */
function columnClasses(column) {
  return [`compatibility-table__column--${column.id}`];
}

/** Returns the environments in which a game works. */
function workingEnvironments(record) {
  const environments = record.game.environments ?? {};
  return Object.keys(environments).filter((environment) =>
    environments[environment] === "working"
  );
}

/** Orders machine names by the order of their systems, then by name. */
function orderMachines(values) {
  const systemIndexes = new Map();
  for (const record of model.records) {
    if (record.game.machine && !systemIndexes.has(record.game.machine)) {
      systemIndexes.set(record.game.machine, record.systemIndex);
    }
  }
  return [...values].sort((left, right) =>
    systemIndexes.get(left) - systemIndexes.get(right) ||
    compareTitles(left, right)
  );
}

/** The default sort column. */
const DEFAULT_SORT = "title";

/** Returns the id of the details row of a record. */
function detailsId(record) {
  return `compatibility-details-${record.id}`;
}

/**
 * Returns the main line and the second line of the title of a record. English
 * shows the title above the original title. Japanese shows the original title
 * above the title. A game without an original title has no second line.
 */
function shownTitles(record) {
  const title = record.game.title;
  const original = record.game["title-original"];
  if (original === undefined || original === title) {
    return { main: title, second: undefined };
  }
  return language() === "ja"
    ? { main: original, second: title }
    : { main: title, second: original };
}

/**
 * Renders the main line and the second line of the title. A record with
 * details gets them inside an expand button with a chevron.
 */
function renderTitle(cell, record) {
  const titles = shownTitles(record);
  const name = createElement("span", "compatibility-table__name");
  const main = createElement("span", "compatibility-table__title", titles.main);
  markLanguage(main, titles.main);
  name.append(main);
  if (titles.second !== undefined) {
    const line = createElement(
      "span",
      "compatibility-table__subtitle",
      titles.second,
    );
    markLanguage(line, titles.second);
    name.append(line);
  }
  if (!record.expandable) {
    name.classList.add("compatibility-table__name--plain");
    cell.append(name);
    return;
  }
  const button = createElement("button", "compatibility-table__expand");
  button.type = "button";
  button.setAttribute("aria-expanded", "false");
  button.setAttribute("aria-controls", detailsId(record));
  button.append(
    elements.expandIcon.content.firstElementChild.cloneNode(true),
    name,
  );
  cell.append(button);
}

/** Returns whether a record has a value for at least one detail field. */
function hasDetails(record) {
  return DETAIL_FIELDS.some((field) => {
    const content = field.content(record);
    return content !== undefined && content !== "";
  });
}

/**
 * Returns a list with one small status tag for each rated environment, or
 * undefined for a game without environments.
 */
function renderEnvironments(record) {
  const environments = record.game.environments;
  if (!environments) {
    return undefined;
  }
  const list = createElement("ul", "compatibility-details__environments");
  for (const environment of record.system.environments) {
    const status = environments[environment];
    if (status === undefined) {
      continue;
    }
    const item = document.createElement("li");
    item.append(
      createStatusTag(
        status,
        text("compatibility.environmentStatus", {
          environment: environmentLabel(environment),
          status: statusLabel(status),
        }),
        true,
      ),
    );
    list.append(item);
  }
  return list.children.length === 0 ? undefined : list;
}

/** Builds the definition list of the details row of a record. */
function renderDetails(record) {
  const list = createElement("dl", "compatibility-details");
  for (const field of DETAIL_FIELDS) {
    const content = field.content(record);
    if (content === undefined || content === "") {
      continue;
    }
    const item = createElement("div", "compatibility-details__item");
    if (field.full) {
      item.classList.add("compatibility-details__item--full");
    }
    const term = createElement(
      "dt",
      "compatibility-details__label",
      text(field.label),
    );
    const description = createElement("dd", "compatibility-details__value");
    if (field.className) {
      description.classList.add(field.className);
    }
    if (typeof content === "string") {
      description.textContent = content;
      markLanguage(description, content);
    } else {
      description.append(content);
    }
    item.append(term, description);
    list.append(item);
  }
  return list;
}

/** The page elements. */
const elements = {
  root: document.querySelector(".compatibility"),
  filters: document.querySelector("#filters"),
  searchBox: document.querySelector(".compatibility__toolbar .cds--search"),
  form: document.querySelector("[data-filters]"),
  search: document.querySelector("#search"),
  searchClear: document.querySelector("[data-search-clear]"),
  count: document.querySelector("[data-result-count]"),
  announcement: document.querySelector("[data-result-announcement]"),
  toggle: document.querySelector("[data-filters-toggle]"),
  toggleLabel: document.querySelector("[data-filters-toggle-label]"),
  scrim: document.querySelector("[data-filters-scrim]"),
  close: document.querySelector("[data-filters-close]"),
  show: document.querySelector("[data-filters-show]"),
  clear: document.querySelector("[data-filters-clear]"),
  yearFrom: document.querySelector("[data-year=from]"),
  yearTo: document.querySelector("[data-year=to]"),
  table: document.querySelector("[data-table]"),
  head: document.querySelector("[data-table-head]"),
  body: document.querySelector("[data-table-body]"),
  error: document.querySelector("[data-error]"),
  errorMessage: document.querySelector("[data-error-message]"),
  generated: document.querySelector("[data-generated]"),
  generatedTime: document.querySelector("[data-generated-time]"),
  sortIcons: document.querySelector("#sort-icons"),
  expandIcon: document.querySelector("#expand-icon"),
};

/** The filter, search and sort state of the page. */
const state = {
  query: "",
  selections: new Map(FACETS.map((facet) => [facet.id, new Set()])),
  yearFrom: undefined,
  yearTo: undefined,
  sortColumn: DEFAULT_SORT,
  sortDescending: false,
};

/**
 * The phase of the page ("loading", "ready" or "error"), the error of a failed
 * load, the build time of the database, the loaded database, the game
 * records, the built filter controls and the ids of the records with an open
 * details row.
 */
const model = {
  phase: "loading",
  error: undefined,
  generated: undefined,
  database: undefined,
  records: [],
  facetControls: new Map(),
  openRecords: new Set(),
};

/** The pending live region announcement. */
let announcementTimer;

/** The pending search input. */
let searchTimer;

/** The pending URL write. */
let urlTimer;

/** The elements that the open filter sheet made inert. */
let sheetInertElements = [];

/** Builds the sortable table header from `COLUMNS`. */
function buildTableHead() {
  for (const column of COLUMNS) {
    const header = document.createElement("th");
    header.scope = "col";
    header.dataset.column = column.id;
    header.classList.add(...columnClasses(column));
    const button = createElement("button", "cds--table-sort");
    button.type = "button";
    button.dataset.sort = column.id;
    button.append(createElement("span", "cds--table-sort__label"));
    button.append(
      ...[...elements.sortIcons.content.children].map((icon) =>
        icon.cloneNode(true)
      ),
    );
    header.append(button);
    elements.head.append(header);
  }
  labelTableHead();
  updateSortHeaders();
}

/** Writes the column labels of the active language into the table header. */
function labelTableHead() {
  for (const header of elements.head.children) {
    header.querySelector(".cds--table-sort__label").textContent = text(
      `compatibility.column.${header.dataset.column}`,
    );
  }
}

/** Shows skeleton rows while the database loads. */
function showSkeleton() {
  const fragment = document.createDocumentFragment();
  for (let row = 0; row < SKELETON_ROWS; row++) {
    const tableRow = document.createElement("tr");
    tableRow.setAttribute("aria-hidden", "true");
    for (const column of COLUMNS) {
      const cell = document.createElement("td");
      cell.classList.add(...columnClasses(column));
      cell.append(createElement("span", "cds--skeleton__text"));
      tableRow.append(cell);
    }
    fragment.append(tableRow);
  }
  elements.body.replaceChildren(fragment);
}

/** Returns whether bytes start with the gzip signature. */
function hasGzipSignature(bytes) {
  return bytes.length >= GZIP_SIGNATURE.length &&
    GZIP_SIGNATURE.every((byte, index) => bytes[index] === byte);
}

/**
 * Fetches the database and returns its JSON. Decompresses a body that starts
 * with the gzip signature. For a file sent with a gzip content encoding the
 * browser decodes the body, and the bytes hold the JSON.
 */
async function loadDatabase() {
  const response = await fetch(new URL(DATABASE_URL, document.baseURI), {
    cache: "no-cache",
  });
  if (!response.ok || response.body === null) {
    throw new PageError("compatibility.error.status", {
      status: response.status,
    });
  }
  const bytes = new Uint8Array(await response.arrayBuffer());
  const compressed = hasGzipSignature(bytes);
  if (compressed && typeof DecompressionStream !== "function") {
    throw new PageError("compatibility.error.decompression");
  }
  try {
    if (!compressed) {
      return JSON.parse(new TextDecoder().decode(bytes));
    }
    const stream = new Blob([bytes]).stream().pipeThrough(
      new DecompressionStream("gzip"),
    );
    return await new Response(stream).json();
  } catch {
    throw new PageError(FORMAT_ERROR);
  }
}

/** Returns whether a value is a plain object. */
function isObject(value) {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** Returns the strings of a value that should be a string array. */
function stringArray(value) {
  return Array.isArray(value)
    ? value.filter((item) => typeof item === "string")
    : [];
}

/**
 * Returns a game with the keys the page reads, each of the expected type.
 * Throws for a game without a title or a status.
 */
function normalizeGame(game) {
  if (
    !isObject(game) || typeof game.title !== "string" ||
    typeof game.status !== "string"
  ) {
    throw new PageError(FORMAT_ERROR);
  }
  const normalized = {};
  for (const key of GAME_TEXT_KEYS) {
    if (typeof game[key] === "string" && game[key] !== "") {
      normalized[key] = game[key];
    }
  }
  if (isObject(game.notes)) {
    normalized.notes = Object.fromEntries(
      Object.entries(game.notes).filter(([, text]) =>
        typeof text === "string" && text !== ""
      ),
    );
  }
  if (Number.isInteger(game.year)) {
    normalized.year = game.year;
  }
  if (isObject(game.environments)) {
    normalized.environments = Object.fromEntries(
      Object.entries(game.environments).filter(([, status]) =>
        typeof status === "string"
      ),
    );
  }
  if (Array.isArray(game.features)) {
    normalized.features = stringArray(game.features);
  }
  return normalized;
}

/**
 * Returns the names of each genre by language. Drops every name that is not
 * a non-empty string.
 */
function normalizeGenres(genres) {
  if (!isObject(genres)) {
    return {};
  }
  return Object.fromEntries(
    Object.entries(genres).filter(([, names]) => isObject(names)).map((
      [genre, names],
    ) => [
      genre,
      Object.fromEntries(
        Object.entries(names).filter(([, name]) =>
          typeof name === "string" && name !== ""
        ),
      ),
    ]),
  );
}

/**
 * Checks the shape of the database and returns a copy with the fields the
 * page reads. A missing environment list becomes empty. Throws
 * for a shape the page cannot show.
 */
function normalizeDatabase(data) {
  if (!isObject(data) || !Array.isArray(data.systems)) {
    throw new PageError(FORMAT_ERROR);
  }
  const systems = data.systems.map((system) => {
    if (
      !isObject(system) || typeof system.id !== "string" ||
      typeof system.name !== "string" || !Array.isArray(system.games)
    ) {
      throw new PageError(FORMAT_ERROR);
    }
    return {
      id: system.id,
      name: system.name,
      shortName: typeof system.shortName === "string" && system.shortName !== ""
        ? system.shortName
        : system.name,
      environments: stringArray(system.environments),
      games: system.games.map(normalizeGame),
    };
  });
  return {
    generated: data.generated,
    genres: normalizeGenres(data.genres),
    systems,
  };
}

/**
 * Flattens the games of all systems into records with an id, a search key and
 * whether the record has details. The search key holds the genre and the
 * notes in every language.
 */
function buildRecords(database) {
  const records = [];
  database.systems.forEach((system, systemIndex) => {
    for (const game of system.games) {
      const search = [
        ...SEARCH_KEYS.map((key) => game[key]),
        ...Object.values(database.genres[game.genre] ?? {}),
        ...Object.values(game.notes ?? {}),
      ]
        .filter((text) => typeof text === "string")
        .map(searchKey)
        .join("\n");
      const record = { id: records.length, game, system, systemIndex, search };
      record.expandable = hasDetails(record);
      records.push(record);
    }
  });
  return records;
}

/** Returns the systems in view for a system selection: all when empty. */
function systemsInView(selected = state.selections.get("system")) {
  return model.database.systems.filter((system) =>
    selected.size === 0 || selected.has(system.id)
  );
}

/** Returns the environments of the systems in their order. */
function environmentsOf(systems) {
  const environments = [];
  for (const system of systems) {
    for (const environment of system.environments) {
      if (!environments.includes(environment)) {
        environments.push(environment);
      }
    }
  }
  return environments;
}

/**
 * Returns the filters that a new system selection leads to: the selections of
 * the scoped facets lose the values that the systems in view lack. `update`
 * applies the same rule to the state.
 */
function filtersForSystems(selectedSystems) {
  const systems = systemsInView(selectedSystems);
  const selections = new Map();
  for (const facet of FACETS) {
    let selected = new Set(state.selections.get(facet.id));
    if (facet.id === "system") {
      selected = new Set(selectedSystems);
    } else if (facet.scoped) {
      const values = scopedValues(facet, systems);
      selected = new Set([...selected].filter((value) => values.has(value)));
    }
    selections.set(facet.id, selected);
  }
  return { ...state, selections };
}

/**
 * Returns the display name of a facet option in `textLanguage`, by default
 * the active language.
 */
function optionLabel(facet, value, textLanguage = language()) {
  return facet.label ? facet.label(value, textLanguage) : value;
}

/**
 * Returns the folded search key of the names of an option in every
 * language.
 */
function optionSearchKey(facet, value) {
  const names = new Set(
    LANGUAGES.map((textLanguage) => optionLabel(facet, value, textLanguage)),
  );
  return [...names].map(searchKey).join("\n");
}

/**
 * Returns the options of a facet in display order. A facet without its own
 * options lists the values of the games. A facet without its own order sorts
 * them by their display names.
 */
function facetOptions(facet) {
  if (facet.options) {
    return facet.options(model.database);
  }
  const values = new Set();
  for (const record of model.records) {
    for (const value of facet.values(record)) {
      values.add(value);
    }
  }
  if (facet.order) {
    return facet.order(values, model.database);
  }
  return [...values].sort((left, right) =>
    compareText(optionLabel(facet, left), optionLabel(facet, right))
  );
}

/** Returns the facet values of the games of the systems in view. */
function scopedValues(facet, systems) {
  const ids = new Set(systems.map((system) => system.id));
  const values = new Set();
  for (const record of model.records) {
    if (ids.has(record.system.id)) {
      for (const value of facet.values(record)) {
        values.add(value);
      }
    }
  }
  return values;
}

/**
 * Builds the checkbox list of one facet. `labelFacet` writes its texts.
 */
function buildFacet(facet) {
  const options = facetOptions(facet);
  const fieldset = createElement(
    "fieldset",
    "cds--checkbox-list filters__group",
  );
  fieldset.dataset.facet = facet.id;
  const legend = createElement("legend", "cds--label");
  fieldset.append(legend);
  const long = options.length > LONG_LIST_LENGTH;
  let listFilter;
  if (long) {
    fieldset.classList.add("filters__group--long");
    listFilter = createElement("input", "cds--text-input filters__list-filter");
    listFilter.type = "search";
    listFilter.autocomplete = "off";
    listFilter.id = `filter-${facet.id}-find`;
    listFilter.dataset.listFilter = facet.id;
    fieldset.append(listFilter);
  }
  const list = createElement("ul", "cds--checkbox-list__items");
  const items = new Map();
  options.forEach((value, index) => {
    const id = `filter-${facet.id}-${index}`;
    const item = document.createElement("li");
    const wrapper = createElement("div", "cds--checkbox-wrapper");
    const input = createElement("input", "cds--checkbox");
    input.type = "checkbox";
    input.id = id;
    input.value = value;
    input.dataset.facet = facet.id;
    const label = createElement("label", "cds--checkbox-label");
    label.htmlFor = id;
    const labelText = createElement("span", "cds--checkbox-label-text");
    const count = createElement("span", "cds--checkbox-list__count");
    const number = createElement("span");
    const unit = createElement("span", "cds--visually-hidden");
    count.append(number, unit);
    label.append(labelText, count);
    wrapper.append(input, label);
    item.append(wrapper);
    list.append(item);
    items.set(value, {
      item,
      input,
      labelText,
      number,
      unit,
      search: optionSearchKey(facet, value),
      inScope: true,
    });
  });
  fieldset.append(list);
  const container = elements.form.querySelector(
    `[data-filter-groups="${facet.group}"]`,
  );
  container.append(fieldset);
  model.facetControls.set(facet.id, {
    fieldset,
    legend,
    list,
    items,
    listFilter,
  });
  labelFacet(facet);
}

/**
 * Writes the texts of the active language into the controls of a facet: the
 * legend, the list filter and the option names. Orders the options by their
 * names in the active language. The list filter matches the names of every
 * language.
 */
function labelFacet(facet) {
  const controls = model.facetControls.get(facet.id);
  controls.legend.textContent = text(`compatibility.facet.${facet.id}`);
  if (controls.listFilter) {
    const item = text(`compatibility.facet.${facet.id}.item`);
    controls.listFilter.placeholder = text("compatibility.find.placeholder", {
      item,
    });
    controls.listFilter.setAttribute(
      "aria-label",
      text("compatibility.find.label", { item }),
    );
  }
  for (const [value, option] of controls.items) {
    const label = optionLabel(facet, value);
    option.labelText.textContent = label;
    markLanguage(option.labelText, label);
  }
  controls.list.append(
    ...facetOptions(facet).map((value) => controls.items.get(value).item),
  );
}

/**
 * Hides the options of the scoped facets that the systems in view lack and
 * drops their selection. Hides a facet without options and the list filter
 * of a list that became short.
 */
function updateScopes() {
  const systems = systemsInView();
  for (const facet of FACETS) {
    const controls = model.facetControls.get(facet.id);
    const selected = state.selections.get(facet.id);
    const values = facet.scoped ? scopedValues(facet, systems) : undefined;
    let visible = 0;
    for (const [value, option] of controls.items) {
      option.inScope = values === undefined || values.has(value);
      if (option.inScope) {
        visible++;
      } else {
        selected.delete(value);
      }
    }
    controls.fieldset.hidden = visible === 0;
    if (controls.listFilter) {
      const short = visible <= LONG_LIST_LENGTH;
      if (short) {
        controls.listFilter.value = "";
      }
      controls.listFilter.hidden = short;
      controls.fieldset.classList.toggle("filters__group--long", !short);
    }
    applyListFilter(controls);
  }
}

/** Hides the options of a long list that miss the text of its list filter. */
function applyListFilter(controls) {
  const tokens = controls.listFilter
    ? searchTokens(controls.listFilter.value)
    : [];
  for (const option of controls.items.values()) {
    option.item.hidden = !option.inScope ||
      !tokens.every((token) => matchesToken(option.search, token));
  }
}

/**
 * Returns whether a record passes the filters, leaving out one facet. The
 * filters default to the state.
 */
function matches(record, tokens, skippedFacet, filters = state) {
  for (const facet of FACETS) {
    const selected = filters.selections.get(facet.id);
    if (facet.id === skippedFacet || selected.size === 0) {
      continue;
    }
    if (!facet.values(record).some((value) => selected.has(value))) {
      return false;
    }
  }
  const game = record.game;
  if (filters.yearFrom !== undefined || filters.yearTo !== undefined) {
    if (game.year === undefined) {
      return false;
    }
    if (filters.yearFrom !== undefined && game.year < filters.yearFrom) {
      return false;
    }
    if (filters.yearTo !== undefined && game.year > filters.yearTo) {
      return false;
    }
  }
  return tokens.every((token) => matchesToken(record.search, token));
}

/** Sorts records by the sort state. Missing values sort last. */
function sortRecords(records) {
  const column = COLUMNS.find((candidate) => candidate.id === state.sortColumn);
  const direction = state.sortDescending ? -1 : 1;
  const keyed = records.map((record) => ({
    record,
    value: column.value(record),
  }));
  keyed.sort((left, right) => {
    const leftMissing = left.value === undefined;
    const rightMissing = right.value === undefined;
    if (leftMissing !== rightMissing) {
      return leftMissing ? 1 : -1;
    }
    if (!leftMissing) {
      const order = column.compare(left.value, right.value);
      if (order !== 0) {
        return order * direction;
      }
    }
    return compareTitles(left.record.game.title, right.record.game.title) ||
      left.record.systemIndex - right.record.systemIndex;
  });
  return keyed.map((entry) => entry.record);
}

/**
 * Renders the table rows in one pass. Each record gets an entry row. A record
 * with details also gets a details row under it, which stays hidden until the
 * entry opens.
 */
function renderRows(records) {
  const fragment = document.createDocumentFragment();
  for (const record of records) {
    const row = createElement("tr", "compatibility-table__entry");
    for (const column of COLUMNS) {
      const cell = document.createElement("td");
      cell.classList.add(...columnClasses(column));
      column.render(cell, record);
      row.append(cell);
    }
    if (!record.expandable) {
      fragment.append(row);
      continue;
    }
    row.dataset.record = String(record.id);
    row.classList.add("compatibility-table__entry--expandable");
    const details = createElement("tr", "compatibility-table__details");
    details.id = detailsId(record);
    const cell = document.createElement("td");
    cell.colSpan = COLUMNS.length;
    cell.append(renderDetails(record));
    details.append(cell);
    setRowOpen(row, details, model.openRecords.has(record.id));
    fragment.append(row, details);
  }
  if (records.length === 0) {
    const row = document.createElement("tr");
    const cell = createElement(
      "td",
      "compatibility-table__empty",
      text("compatibility.empty"),
    );
    cell.colSpan = COLUMNS.length;
    row.append(cell);
    fragment.append(row);
  }
  elements.body.replaceChildren(fragment);
}

/**
 * Updates the option counts of every facet. An option counts its games under
 * the other filters. A system option counts its games under the filters that
 * a click on it leads to, since a new system selection drops the scoped
 * values the systems in view lack.
 */
function updateCounts(tokens) {
  const selectedSystems = state.selections.get("system");
  const systemCounts = new Map();
  for (const value of model.facetControls.get("system").items.keys()) {
    const filters = selectedSystems.has(value)
      ? state
      : filtersForSystems(new Set([...selectedSystems, value]));
    systemCounts.set(
      value,
      model.records.filter((record) =>
        record.system.id === value &&
        matches(record, tokens, undefined, filters)
      ).length,
    );
  }
  for (const facet of FACETS) {
    if (facet.id === "system") {
      setCounts(facet, systemCounts);
      continue;
    }
    const counts = new Map();
    for (const record of model.records) {
      if (matches(record, tokens, facet.id)) {
        for (const value of facet.values(record)) {
          counts.set(value, (counts.get(value) ?? 0) + 1);
        }
      }
    }
    setCounts(facet, counts);
  }
}

/** Writes the counts into the options of a facet. */
function setCounts(facet, counts) {
  for (const [value, option] of model.facetControls.get(facet.id).items) {
    const count = counts.get(value) ?? 0;
    option.number.textContent = count;
    option.unit.textContent = pluralText("compatibility.optionCount", count);
  }
}

/** Returns the number of active filters, without the search text. */
function activeFilterCount() {
  let count = 0;
  for (const selected of state.selections.values()) {
    count += selected.size;
  }
  if (state.yearFrom !== undefined) count++;
  if (state.yearTo !== undefined) count++;
  return count;
}

/** Updates the sort buttons and the `aria-sort` attributes of the header. */
function updateSortHeaders() {
  for (const header of elements.head.children) {
    const active = header.dataset.column === state.sortColumn;
    const button = header.firstElementChild;
    header.setAttribute(
      "aria-sort",
      active ? (state.sortDescending ? "descending" : "ascending") : "none",
    );
    button.classList.toggle("cds--table-sort--active", active);
    button.classList.toggle(
      "cds--table-sort--descending",
      active && state.sortDescending,
    );
  }
}

/** Writes the state into the URL query. */
function writeUrl() {
  const parameters = new URLSearchParams();
  if (state.query.trim() !== "") {
    parameters.set("q", state.query.trim());
  }
  for (const facet of FACETS) {
    for (const value of state.selections.get(facet.id)) {
      parameters.append(facet.id, value);
    }
  }
  if (state.yearFrom !== undefined) {
    parameters.set("year-from", String(state.yearFrom));
  }
  if (state.yearTo !== undefined) {
    parameters.set("year-to", String(state.yearTo));
  }
  if (state.sortColumn !== DEFAULT_SORT || state.sortDescending) {
    parameters.set("sort", state.sortColumn);
    if (state.sortDescending) {
      parameters.set("order", "descending");
    }
  }
  const query = parameters.toString();
  const url = `${location.pathname}${query ? `?${query}` : ""}${location.hash}`;
  try {
    history.replaceState(history.state, "", url);
  } catch {
    // A browser that limits replaceState keeps the old URL.
  }
}

/** Writes the state into the URL after a short pause. */
function scheduleUrlWrite() {
  clearTimeout(urlTimer);
  urlTimer = setTimeout(writeUrl, URL_WRITE_DELAY);
}

/** Parses a year of the URL query or a year field. */
function parseYear(text) {
  if (text === null || text.trim() === "") {
    return undefined;
  }
  const year = Number(text);
  return Number.isInteger(year) ? year : undefined;
}

/**
 * Reads the state from the URL query. Every multi-select key may repeat, for
 * example `?system=pc98&system=msx`. Unknown values are dropped. An unknown
 * sort column gives the default sort order.
 */
function readUrl() {
  const parameters = new URLSearchParams(location.search);
  state.query = parameters.get("q") ?? "";
  for (const facet of FACETS) {
    const items = model.facetControls.get(facet.id).items;
    const selected = state.selections.get(facet.id);
    selected.clear();
    for (const value of parameters.getAll(facet.id)) {
      if (items.has(value)) {
        selected.add(value);
      }
    }
  }
  state.yearFrom = parseYear(parameters.get("year-from"));
  state.yearTo = parseYear(parameters.get("year-to"));
  const sort = parameters.get("sort") ?? DEFAULT_SORT;
  const known = COLUMNS.some((column) => column.id === sort);
  state.sortColumn = known ? sort : DEFAULT_SORT;
  state.sortDescending = known && parameters.get("order") === "descending";
}

/** Sets the check boxes to the state. */
function syncControls() {
  for (const facet of FACETS) {
    const selected = state.selections.get(facet.id);
    for (const [value, option] of model.facetControls.get(facet.id).items) {
      option.input.checked = selected.has(value);
    }
  }
}

/**
 * Sets the text fields to the state. Runs only on load and on a reset, so a
 * field keeps the partial input the user is typing.
 */
function syncFields() {
  elements.search.value = state.query;
  elements.yearFrom.value = state.yearFrom ?? "";
  elements.yearTo.value = state.yearTo ?? "";
  for (const controls of model.facetControls.values()) {
    if (controls.listFilter) {
      controls.listFilter.value = "";
    }
  }
}

/** Announces the result count in the live region after a short pause. */
function announce(text) {
  clearTimeout(announcementTimer);
  announcementTimer = setTimeout(() => {
    elements.announcement.textContent = text;
  }, ANNOUNCEMENT_DELAY);
}

/** Applies the state to the table, the counts, the controls and the URL. */
function update() {
  updateScopes();
  syncControls();
  const tokens = searchTokens(state.query);
  const visible = model.records.filter((record) => matches(record, tokens));
  renderRows(sortRecords(visible));
  updateCounts(tokens);
  updateSortHeaders();
  const count = pluralText("compatibility.count", model.records.length, {
    shown: visible.length,
  });
  elements.count.textContent = count;
  elements.show.textContent = pluralText(
    "compatibility.show",
    visible.length,
  );
  announce(count);
  const filters = activeFilterCount();
  elements.clear.disabled = filters === 0;
  elements.toggleLabel.textContent = filters === 0
    ? text("compatibility.filters.toggle")
    : text("compatibility.filters.toggleCount", { count: filters });
  scheduleUrlWrite();
}

/**
 * Opens or closes the filter panel of the narrow layout. The open panel is a
 * modal side sheet: the rest of the page is inert and does not scroll, and
 * the focus goes to the close button of the sheet.
 */
function setFiltersOpen(open) {
  elements.root.dataset.filtersOpen = String(open);
  elements.toggle.setAttribute("aria-expanded", String(open));
  setSheetModal(open && !WIDE_LAYOUT.matches);
}

/**
 * Makes the filter panel a modal dialog or a plain panel. A modal sheet makes
 * the siblings of the panel and of its ancestors inert.
 */
function setSheetModal(modal) {
  const active = elements.filters.getAttribute("aria-modal") === "true";
  if (modal === active) {
    return;
  }
  if (modal) {
    elements.filters.setAttribute("role", "dialog");
    elements.filters.setAttribute("aria-modal", "true");
    for (
      let element = elements.filters;
      element.parentElement !== null && element !== document.body;
      element = element.parentElement
    ) {
      for (const sibling of element.parentElement.children) {
        if (
          sibling !== element && sibling !== elements.scrim && !sibling.inert
        ) {
          sibling.inert = true;
          sheetInertElements.push(sibling);
        }
      }
    }
    document.documentElement.classList.add("compatibility-sheet-open");
    document.addEventListener("keydown", handleSheetKey);
    elements.close.focus();
  } else {
    elements.filters.removeAttribute("role");
    elements.filters.removeAttribute("aria-modal");
    for (const element of sheetInertElements) {
      element.inert = false;
    }
    sheetInertElements = [];
    document.documentElement.classList.remove("compatibility-sheet-open");
    document.removeEventListener("keydown", handleSheetKey);
  }
}

/** Closes the filter sheet and returns the focus to the filter button. */
function closeFilterSheet() {
  setFiltersOpen(false);
  elements.toggle.focus();
}

/** Closes the filter sheet on the Escape key. */
function handleSheetKey(event) {
  if (event.key === "Escape") {
    event.preventDefault();
    closeFilterSheet();
  }
}

/**
 * Clears every filter and keeps the search text and the sort order. The
 * button disables itself, so its keyboard focus passes to the first filter.
 */
function clearFilters() {
  const hadFocus = document.activeElement === elements.clear;
  for (const selected of state.selections.values()) {
    selected.clear();
  }
  state.yearFrom = undefined;
  state.yearTo = undefined;
  syncFields();
  update();
  if (hadFocus) {
    elements.form.querySelector(
      "fieldset:not([hidden]) li:not([hidden]) .cds--checkbox",
    )?.focus();
  }
}

/** Handles a change of a filter control. */
function handleFilterChange(event) {
  const target = event.target;
  if (target.dataset.listFilter) {
    applyListFilter(model.facetControls.get(target.dataset.listFilter));
    return;
  }
  if (target.dataset.facet) {
    const selected = state.selections.get(target.dataset.facet);
    if (target.checked) {
      selected.add(target.value);
    } else {
      selected.delete(target.value);
    }
  } else if (target === elements.yearFrom || target === elements.yearTo) {
    const key = target === elements.yearFrom ? "yearFrom" : "yearTo";
    const year = parseYear(target.value);
    if (year === state[key]) {
      return;
    }
    state[key] = year;
  } else {
    return;
  }
  update();
}

/** Shows or hides the details row of an entry row. */
function setRowOpen(row, details, open) {
  row.classList.toggle("compatibility-table__entry--open", open);
  row.querySelector(".compatibility-table__expand").setAttribute(
    "aria-expanded",
    String(open),
  );
  details.hidden = !open;
}

/**
 * Handles a click on an entry row: opens or closes its details row. A click
 * that ends a text selection in the row keeps the row as it is.
 */
function handleRowClick(event) {
  const row = event.target.closest("tr[data-record]");
  if (row === null) {
    return;
  }
  const onButton = event.target.closest(".compatibility-table__expand") !==
    null;
  if (!onButton && !(globalThis.getSelection()?.isCollapsed ?? true)) {
    return;
  }
  const id = Number(row.dataset.record);
  const open = !model.openRecords.has(id);
  if (open) {
    model.openRecords.add(id);
  } else {
    model.openRecords.delete(id);
  }
  setRowOpen(row, row.nextElementSibling, open);
}

/** Handles a click on a sort button of the table header. */
function handleSortClick(event) {
  const button = event.target.closest("[data-sort]");
  if (button === null) {
    return;
  }
  const column = button.dataset.sort;
  if (column === state.sortColumn) {
    state.sortDescending = !state.sortDescending;
  } else {
    state.sortColumn = column;
    state.sortDescending = false;
  }
  update();
}

/** Connects the event handlers of the controls. */
function connectEvents() {
  elements.form.addEventListener("submit", (event) => event.preventDefault());
  elements.form.addEventListener("change", handleFilterChange);
  elements.form.addEventListener("input", (event) => {
    if (event.target.type === "number" || event.target.dataset.listFilter) {
      handleFilterChange(event);
    }
  });
  elements.search.addEventListener("input", () => {
    clearTimeout(searchTimer);
    searchTimer = setTimeout(() => {
      state.query = elements.search.value;
      update();
    }, SEARCH_DELAY);
  });
  elements.searchClear.addEventListener("click", () => {
    clearTimeout(searchTimer);
    state.query = "";
    elements.search.value = "";
    update();
    elements.search.focus();
  });
  elements.clear.addEventListener("click", clearFilters);
  elements.head.addEventListener("click", handleSortClick);
  elements.body.addEventListener("click", handleRowClick);
  elements.toggle.addEventListener("click", () => {
    setFiltersOpen(elements.root.dataset.filtersOpen !== "true");
  });
  elements.close.addEventListener("click", closeFilterSheet);
  elements.show.addEventListener("click", closeFilterSheet);
  elements.scrim.addEventListener("click", closeFilterSheet);
  WIDE_LAYOUT.addEventListener("change", () => {
    if (WIDE_LAYOUT.matches) {
      setFiltersOpen(false);
    }
  });
}

/** Shows the build time of the database. */
function showGenerated(generated) {
  const date = new Date(generated);
  if (Number.isNaN(date.getTime())) {
    return;
  }
  model.generated = date;
  elements.generatedTime.dateTime = date.toISOString();
  renderGenerated();
  elements.generated.hidden = false;
}

/** Writes the build time of the database in the active language. */
function renderGenerated() {
  if (model.generated === undefined) {
    return;
  }
  elements.generatedTime.textContent = new Intl.DateTimeFormat(language(), {
    dateStyle: "long",
  }).format(model.generated);
  renderText(elements.generated, "compatibility.generated", {
    date: elements.generatedTime,
  });
}

/**
 * Shows the error notification. Hides the search, the filters and the table,
 * which have no data to work on.
 */
function showError(error) {
  model.phase = "error";
  model.error = error;
  elements.root.dataset.state = "error";
  elements.body.replaceChildren();
  elements.table.removeAttribute("aria-busy");
  elements.form.inert = true;
  elements.search.disabled = true;
  for (const button of elements.head.querySelectorAll("button")) {
    button.disabled = true;
  }
  elements.searchBox.hidden = true;
  elements.filters.hidden = true;
  elements.table.hidden = true;
  renderError();
  elements.error.hidden = false;
  elements.toggle.hidden = true;
}

/** Writes the error message and the count of the failed load. */
function renderError() {
  elements.errorMessage.textContent = errorText(model.error);
  elements.count.textContent = text("compatibility.noGames");
}

/**
 * Returns the focused expand button of the table as the id of its record, or
 * undefined. A new render of the rows replaces the button.
 */
function focusedRecord() {
  const focused = document.activeElement;
  if (!elements.body.contains(focused)) {
    return undefined;
  }
  return focused.closest("tr[data-record]")?.dataset.record;
}

/**
 * Renders the texts of the page in the active language. Keeps the filters,
 * the sort order, the open details rows and the focus.
 */
function renderLanguage() {
  labelTableHead();
  renderGenerated();
  if (model.phase === "loading") {
    elements.count.textContent = text("compatibility.loading");
    return;
  }
  if (model.phase === "error") {
    renderError();
    return;
  }
  const focused = document.activeElement;
  const record = focusedRecord();
  for (const facet of FACETS) {
    labelFacet(facet);
  }
  update();
  if (record !== undefined) {
    elements.body.querySelector(
      `tr[data-record="${record}"] .compatibility-table__expand`,
    )?.focus({ preventScroll: true });
  } else if (focused?.isConnected && document.activeElement !== focused) {
    focused.focus({ preventScroll: true });
  }
}

/** Loads the database and starts the page. */
async function main() {
  buildTableHead();
  showSkeleton();
  elements.count.textContent = text("compatibility.loading");
  onLanguageChange(renderLanguage);
  try {
    const database = normalizeDatabase(await loadDatabase());
    model.database = database;
    model.records = buildRecords(database);
    for (const facet of FACETS) {
      buildFacet(facet);
    }
    showGenerated(database.generated);
    readUrl();
    syncFields();
    model.phase = "ready";
    update();
    connectEvents();
    elements.table.removeAttribute("aria-busy");
    elements.form.inert = false;
    elements.search.disabled = false;
  } catch (error) {
    showError(error);
  }
}

main();
