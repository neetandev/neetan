/**
 * Builds the project website. Validates the compatibility files of
 * `compatibility/`, merges them, writes the gzip database of the
 * compatibility page and copies the static files of the site with the logo,
 * the icons and the screenshot.
 *
 * Usage: `deno run --allow-read --allow-write site/build.ts <output folder> [data folder]`
 *
 * The data folder defaults to `compatibility/` of the project root.
 */

/** One emulated system with its model names and compatibility fields. */
interface SystemDefinition {
  /** The id, equal to the folder name under `config/`. */
  id: string;
  /** The display name of the system family. */
  name: string;
  /** The short display name of the system family for narrow places. */
  shortName: string;
  /** The values of the `machine` config key for this system. */
  models: readonly string[];
  /** The environments an entry rates separately. */
  environments: readonly string[];
  /**
   * The models that can run an environment, for the environments that not
   * every model can run. An entry of another model rates that environment
   * "n/a".
   */
  environmentModels: Readonly<Record<string, readonly string[]>>;
  /**
   * Pairs of environments `[source, target]`. A game that works in the source
   * environment also works in the target on every model that runs the target.
   */
  workingImplications: readonly (readonly [string, string])[];
  /** The models that accept the `cpu-mode` config key. */
  cpuModeModels: readonly string[];
  /** The values of the `boot-mode` config key for this system. */
  bootModes: readonly string[];
  /** The extra features an entry may list. */
  features: readonly string[];
}

/** The systems in the order of the merged database. */
const SYSTEMS: readonly SystemDefinition[] = [
  {
    id: "pc98",
    name: "NEC PC-9801 / PC-9821",
    shortName: "PC-98",
    models: [
      "PC9801F",
      "PC9801VM",
      "PC9801VX",
      "PC9801RS",
      "PC9801RA",
      "PC9821AS",
      "PC9821AP",
    ],
    environments: ["rom-bios", "hle-bios", "hle-os"],
    environmentModels: {
      "rom-bios": ["PC9801F", "PC9801VM", "PC9801VX", "PC9801RS", "PC9801RA"],
    },
    workingImplications: [["hle-bios", "rom-bios"]],
    cpuModeModels: ["PC9801F", "PC9801VM", "PC9801VX"],
    bootModes: [],
    features: [
      "pegc",
      "ga-1280a",
      "pc-9801-14",
      "amd-98",
      "mt32",
      "sc55",
      "sc88",
    ],
  },
  {
    id: "pc88va",
    name: "NEC PC-88VA2",
    shortName: "PC-88VA",
    models: ["PC88VA2"],
    environments: [],
    environmentModels: {},
    workingImplications: [],
    cpuModeModels: [],
    bootModes: [],
    features: [],
  },
  {
    id: "pc88",
    name: "NEC PC-8001 / PC-8801",
    shortName: "PC-88",
    models: ["PC8801MC"],
    environments: [],
    environmentModels: {},
    workingImplications: [],
    cpuModeModels: ["PC8801MC"],
    bootModes: ["v1s", "v1h", "v2", "n", "n80", "n80sr"],
    features: [],
  },
  {
    id: "pc6000",
    name: "NEC PC-6001 / PC-6601",
    shortName: "PC-6000",
    models: ["PC6001", "PC6001MK2", "PC6601", "PC6001MK2SR", "PC6601SR"],
    environments: [],
    environmentModels: {},
    workingImplications: [],
    cpuModeModels: [],
    bootModes: [],
    features: [],
  },
  {
    id: "msx",
    name: "MSX / MSX2 / MSX2+",
    shortName: "MSX",
    models: ["MSX", "MSX2", "MSX2PLUS"],
    environments: [],
    environmentModels: {},
    workingImplications: [],
    cpuModeModels: [],
    bootModes: [],
    features: [],
  },
  {
    id: "towns",
    name: "Fujitsu FM Towns",
    shortName: "FM Towns",
    models: ["FMTowns", "FMTownsIICX", "FMTownsIIMX"],
    environments: ["rom-bios", "hle-bios"],
    environmentModels: {},
    workingImplications: [],
    cpuModeModels: ["FMTownsIICX", "FMTownsIIMX"],
    bootModes: [],
    features: ["mt32", "sc55"],
  },
  {
    id: "fm7",
    name: "Fujitsu FM-7 / FM-77AV",
    shortName: "FM-7",
    models: ["FM7", "FM77AV"],
    environments: [],
    environmentModels: {},
    workingImplications: [],
    cpuModeModels: [],
    bootModes: ["basic", "dos"],
    features: [],
  },
  {
    id: "x68k",
    name: "Sharp X68000",
    shortName: "X68000",
    models: ["X68000", "X68000SUPER", "X68000XVI"],
    environments: [],
    environmentModels: {},
    workingImplications: [],
    cpuModeModels: ["X68000XVI"],
    bootModes: [],
    features: ["mt32", "sc55"],
  },
  {
    id: "x1",
    name: "Sharp X1",
    shortName: "X1",
    models: ["X1", "X1TURBO"],
    environments: [],
    environmentModels: {},
    workingImplications: [],
    cpuModeModels: [],
    bootModes: [],
    features: [],
  },
  {
    id: "at",
    name: "IBM PC/AT (DOS/V)",
    shortName: "PC/AT",
    models: ["AT486DX50", "AT486DX66"],
    environments: [],
    environmentModels: {},
    workingImplications: [],
    cpuModeModels: ["AT486DX50", "AT486DX66"],
    bootModes: [],
    features: ["mt32", "sc55"],
  },
];

/** The keys of a system file. */
const FILE_KEYS: readonly string[] = ["system", "environments", "games"];

/** The keys of a game entry. */
const GAME_KEYS: readonly string[] = [
  "title",
  "title-original",
  "developer",
  "publisher",
  "year",
  "genre",
  "notes",
  "machine",
  "cpu-mode",
  "boot-mode",
  "status",
  "version",
  "environments",
  "features",
];

/** The keys of a game entry that hold free text. */
const TEXT_KEYS: readonly string[] = [
  "title",
  "title-original",
  "developer",
  "publisher",
  "genre",
];

/** The languages of the site. Each note holds one text per language. */
const LANGUAGES: readonly string[] = ["en", "ja"];

/**
 * The allowed genres. The key is the genre of the data, which is also the
 * English name. The value holds the Japanese name.
 */
const GENRES: Readonly<Record<string, { readonly ja: string }>> = {
  "Action": { ja: "アクション" },
  "Action RPG": { ja: "アクションRPG" },
  "Adventure": { ja: "アドベンチャー" },
  "Board game": { ja: "ボードゲーム" },
  "First-person shooter": { ja: "FPS" },
  "Fighting": { ja: "対戦格闘" },
  "Mahjong": { ja: "麻雀" },
  "Puzzle": { ja: "パズル" },
  "Racing": { ja: "レース" },
  "RPG": { ja: "RPG" },
  "Shooter": { ja: "シューティング" },
  "Simulation": { ja: "シミュレーション" },
  "Sports": { ja: "スポーツ" },
  "Strategy": { ja: "戦略シミュレーション" },
};

/** The compatibility states of a game. */
const STATUSES: readonly string[] = ["working", "issues", "broken", "untested"];

/** The states of one environment of a game. */
const ENVIRONMENT_STATUSES: readonly string[] = [...STATUSES, "n/a"];

/**
 * The form of an emulator release: a four-digit year, a month from 1 to 12
 * and a patch number, without leading zeros, for example `2026.12.3`.
 */
const VERSION_PATTERN = /^[1-9]\d{3}\.([1-9]|1[0-2])\.(0|[1-9]\d*)$/;

/** The values of the `cpu-mode` config key. */
const CPU_MODES: readonly string[] = ["low", "high"];

/** The first release year a game may carry. */
const FIRST_YEAR = 1970;

/** The last release year a game may carry. */
const LAST_YEAR = 2100;

/** The default folder of the compatibility files, next to the `site/` folder. */
const DEFAULT_DATA_FOLDER = `${import.meta.dirname}/../compatibility`;

/** The path of the database below the output folder. */
const DATABASE_PATH = "compatibility/compatibility.json.gz";

/** The folder of the static site files, next to this script. */
const SITE_FOLDER = `${import.meta.dirname}`;

/** The project root folder. */
const PROJECT_FOLDER = `${import.meta.dirname}/..`;

/** The files of the site folder that the static copy leaves out. */
const SKIPPED_SITE_FILES: readonly string[] = ["build.ts"];

/** The folder below the project root that holds the logo and the icons. */
const ARTWORK_FOLDER = "artwork";

/** The project files copied into the assets folder of the output. */
const PROJECT_ASSETS: readonly string[] = [
  "artwork/logo.png",
  "assets/01-Manager.png",
  "assets/01-Manager-ja.png",
];

/** The name pattern of the icon files of the artwork folder. */
const ICON_PATTERN = /^icon_.+\.png$/;

/** The folder below the output folder that receives the project assets. */
const OUTPUT_ASSETS_FOLDER = "assets";

/** A parsed compatibility file. */
interface SystemFile {
  /** The file name, for example `pc98.json`. */
  fileName: string;
  /** The parsed JSON content. */
  content: unknown;
}

/** A game entry as the validator accepts it. */
type Game = Record<string, unknown>;

/** A system of the merged database. */
interface DatabaseSystem {
  /** The system id. */
  id: string;
  /** The display name of the system family. */
  name: string;
  /** The short display name of the system family. */
  shortName: string;
  /** The environments an entry rates separately. */
  environments: readonly string[];
  /** The game entries in title order. */
  games: Game[];
}

/** The merged database the compatibility page loads. */
interface Database {
  /** The build time as an ISO 8601 timestamp. */
  generated: string;
  /** The names of each genre by language, keyed by the genre of the data. */
  genres: Record<string, Record<string, string>>;
  /** Every supported system in the order of `SYSTEMS`. */
  systems: DatabaseSystem[];
}

/**
 * Returns the sort key of a title: compatibility decomposition, combining
 * marks removed, lower case. An o with macron sorts as a plain o.
 */
export function titleSortKey(title: string): string {
  return title.normalize("NFKD").replace(/\p{M}/gu, "").toLowerCase();
}

/**
 * Compares two titles by their sort keys in UTF-16 code unit order. Equal
 * keys fall back to the code unit order of the titles.
 */
export function compareTitles(left: string, right: string): number {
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
 * Compares two release versions of the form `YYYY.M.P` in release order. Each
 * part compares as a number. Returns a negative number, zero or a positive
 * number.
 */
export function compareVersions(left: string, right: string): number {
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

/** Returns whether `value` is a plain JSON object. */
function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** Returns whether `value` is a non-empty string without outer whitespace. */
function isText(value: unknown): value is string {
  return typeof value === "string" && value.length > 0 &&
    value.trim() === value;
}

/** Reads and parses every `*.json` file of `folder`, sorted by file name. */
async function readSystemFiles(
  folder: string,
  errors: string[],
): Promise<SystemFile[]> {
  const fileNames: string[] = [];
  try {
    for await (const entry of Deno.readDir(folder)) {
      if (entry.isFile && entry.name.endsWith(".json")) {
        fileNames.push(entry.name);
      }
    }
  } catch (error) {
    errors.push(
      `${folder}: cannot read the data folder: ${(error as Error).message}`,
    );
    return [];
  }
  if (fileNames.length === 0) {
    errors.push(`${folder}: the data folder holds no *.json file`);
    return [];
  }
  fileNames.sort();
  const files: SystemFile[] = [];
  for (const fileName of fileNames) {
    let text: string;
    try {
      text = await Deno.readTextFile(`${folder}/${fileName}`);
    } catch (error) {
      errors.push(`${fileName}: cannot read: ${(error as Error).message}`);
      continue;
    }
    try {
      files.push({ fileName, content: JSON.parse(text) });
    } catch (error) {
      errors.push(`${fileName}: invalid JSON: ${(error as Error).message}`);
    }
  }
  return files;
}

/** Validates one game entry of `system` and returns its errors. */
function validateGame(
  system: SystemDefinition,
  game: unknown,
  label: string,
): string[] {
  if (!isObject(game)) {
    return [`${label}: the entry must be a JSON object`];
  }
  const errors: string[] = [];
  for (const key of Object.keys(game)) {
    if (!GAME_KEYS.includes(key)) {
      errors.push(`${label}: unknown key "${key}"`);
    }
  }
  for (const key of TEXT_KEYS) {
    if (key in game && !isText(game[key])) {
      errors.push(
        `${label}: "${key}" must be a non-empty string without outer whitespace`,
      );
    }
  }
  if (!("title" in game)) {
    errors.push(`${label}: missing required key "title"`);
  }
  if (isText(game.genre) && !Object.hasOwn(GENRES, game.genre)) {
    errors.push(
      `${label}: unknown genre "${game.genre}", add it with its Japanese name to GENRES in site/build.ts`,
    );
  }
  if ("notes" in game) {
    errors.push(...validateNotes(game.notes, label));
  }
  if (!("status" in game)) {
    errors.push(`${label}: missing required key "status"`);
  } else if (!STATUSES.includes(game.status as string)) {
    errors.push(
      `${label}: bad status ${JSON.stringify(game.status)}, expected one of ${
        STATUSES.join(", ")
      }`,
    );
  }
  errors.push(...validateVersion(game, label));
  if ("year" in game) {
    const year = game.year;
    if (
      typeof year !== "number" || !Number.isInteger(year) ||
      year < FIRST_YEAR || year > LAST_YEAR
    ) {
      errors.push(
        `${label}: bad year ${
          JSON.stringify(year)
        }, expected a number from ${FIRST_YEAR} to ${LAST_YEAR}`,
      );
    }
  }
  if ("machine" in game && !system.models.includes(game.machine as string)) {
    errors.push(
      `${label}: unknown model ${
        JSON.stringify(game.machine)
      }, expected one of ${system.models.join(", ")}`,
    );
  }
  if ("cpu-mode" in game) {
    if (system.cpuModeModels.length === 0) {
      errors.push(`${label}: system "${system.id}" has no "cpu-mode"`);
    } else if (!system.cpuModeModels.includes(game.machine as string)) {
      errors.push(
        `${label}: "cpu-mode" needs a "machine" of ${
          system.cpuModeModels.join(", ")
        }`,
      );
    } else if (!CPU_MODES.includes(game["cpu-mode"] as string)) {
      errors.push(
        `${label}: bad cpu-mode ${
          JSON.stringify(game["cpu-mode"])
        }, expected one of ${CPU_MODES.join(", ")}`,
      );
    }
  }
  if ("boot-mode" in game) {
    if (system.bootModes.length === 0) {
      errors.push(`${label}: system "${system.id}" has no "boot-mode"`);
    } else if (!system.bootModes.includes(game["boot-mode"] as string)) {
      errors.push(
        `${label}: bad boot-mode ${
          JSON.stringify(game["boot-mode"])
        }, expected one of ${system.bootModes.join(", ")}`,
      );
    }
  }
  if ("environments" in game) {
    errors.push(...validateGameEnvironments(system, game.environments, label));
  }
  if (system.models.includes(game.machine as string)) {
    errors.push(...validateEnvironmentModels(system, game, label));
  }
  errors.push(...validateWorkingImplications(system, game, label));
  if ("features" in game) {
    errors.push(...validateFeatures(system, game.features, label));
  }
  return errors;
}

/**
 * Validates the `notes` object of a game entry: one non-empty text without
 * outer whitespace for each language of `LANGUAGES` and no other key.
 */
function validateNotes(notes: unknown, label: string): string[] {
  const expected = LANGUAGES.map((language) => `"${language}"`).join(" and ");
  if (!isObject(notes)) {
    return [
      `${label}: "notes" must be an object with the keys ${expected}, found ${
        JSON.stringify(notes)
      }`,
    ];
  }
  const errors: string[] = [];
  for (const key of Object.keys(notes)) {
    if (!LANGUAGES.includes(key)) {
      errors.push(
        `${label}: unknown key "${key}" in "notes", expected ${expected}`,
      );
    }
  }
  for (const language of LANGUAGES) {
    if (!(language in notes)) {
      errors.push(`${label}: missing required key "${language}" in "notes"`);
    } else if (!isText(notes[language])) {
      errors.push(
        `${label}: "notes.${language}" must be a non-empty string without outer whitespace`,
      );
    }
  }
  return errors;
}

/**
 * Validates the `version` key of a game entry. A rated entry needs the
 * release since which its status applies. An untested entry has none.
 */
function validateVersion(game: Game, label: string): string[] {
  if (!STATUSES.includes(game.status as string)) {
    return [];
  }
  if (game.status === "untested") {
    return "version" in game
      ? [`${label}: an untested entry must leave out "version"`]
      : [];
  }
  if (!("version" in game)) {
    return [
      `${label}: missing required key "version" for status "${game.status}"`,
    ];
  }
  if (typeof game.version !== "string" || !VERSION_PATTERN.test(game.version)) {
    return [
      `${label}: bad version ${
        JSON.stringify(game.version)
      }, expected a release like "2026.12.3" (YYYY.M.P without leading zeros)`,
    ];
  }
  return [];
}

/** Validates the `environments` object of a game entry. */
function validateGameEnvironments(
  system: SystemDefinition,
  environments: unknown,
  label: string,
): string[] {
  if (system.environments.length === 0) {
    return [`${label}: system "${system.id}" declares no environments`];
  }
  if (!isObject(environments)) {
    return [`${label}: "environments" must be an object`];
  }
  const errors: string[] = [];
  for (const [environment, status] of Object.entries(environments)) {
    if (!system.environments.includes(environment)) {
      errors.push(
        `${label}: unknown environment "${environment}", expected one of ${
          system.environments.join(", ")
        }`,
      );
    } else if (!ENVIRONMENT_STATUSES.includes(status as string)) {
      errors.push(
        `${label}: bad status ${
          JSON.stringify(status)
        } of environment "${environment}", expected one of ${
          ENVIRONMENT_STATUSES.join(", ")
        }`,
      );
    }
  }
  return errors;
}

/**
 * Checks the working implications of the system: an entry that works in the
 * source environment also works in the target when its machine runs the
 * target. An entry without a known machine is checked only for a target that
 * every model runs.
 */
function validateWorkingImplications(
  system: SystemDefinition,
  game: Game,
  label: string,
): string[] {
  if (!isObject(game.environments)) {
    return [];
  }
  const environments = game.environments;
  const machine = game.machine as string;
  const model = typeof game.machine === "string" ? ` of model ${machine}` : "";
  const errors: string[] = [];
  for (const [source, target] of system.workingImplications) {
    const models = system.environmentModels[target];
    const runsTarget = models === undefined || models.includes(machine);
    if (
      runsTarget && environments[source] === "working" &&
      environments[target] !== "working"
    ) {
      errors.push(
        `${label}: environment "${target}"${model} must be "working", a game that works in "${source}" also works in "${target}"`,
      );
    }
  }
  return errors;
}

/**
 * Checks that an entry rates "n/a" every environment its machine cannot run.
 */
function validateEnvironmentModels(
  system: SystemDefinition,
  game: Game,
  label: string,
): string[] {
  const machine = game.machine as string;
  const environments = isObject(game.environments) ? game.environments : {};
  const errors: string[] = [];
  for (
    const [environment, models] of Object.entries(system.environmentModels)
  ) {
    if (!models.includes(machine) && environments[environment] !== "n/a") {
      errors.push(
        `${label}: environment "${environment}" must be "n/a" for model ${machine}, only ${
          models.join(", ")
        } run it`,
      );
    }
  }
  return errors;
}

/** Validates the `features` array of a game entry. */
function validateFeatures(
  system: SystemDefinition,
  features: unknown,
  label: string,
): string[] {
  if (!Array.isArray(features) || features.length === 0) {
    return [`${label}: "features" must be a non-empty array`];
  }
  const errors: string[] = [];
  const seen = new Set<unknown>();
  for (const feature of features) {
    if (!system.features.includes(feature)) {
      errors.push(
        `${label}: unknown feature ${
          JSON.stringify(feature)
        }, expected one of ${system.features.join(", ") || "none"}`,
      );
    } else if (seen.has(feature)) {
      errors.push(`${label}: duplicate feature "${feature}"`);
    }
    seen.add(feature);
  }
  return errors;
}

/** Validates one compatibility file and returns its errors. */
function validateSystemFile(file: SystemFile): string[] {
  const { fileName, content } = file;
  if (!isObject(content)) {
    return [`${fileName}: the file must hold a JSON object`];
  }
  const errors: string[] = [];
  for (const key of Object.keys(content)) {
    if (!FILE_KEYS.includes(key)) {
      errors.push(`${fileName}: unknown key "${key}"`);
    }
  }
  if (!("system" in content)) {
    errors.push(`${fileName}: missing required key "system"`);
    return errors;
  }
  if (typeof content.system !== "string") {
    errors.push(
      `${fileName}: "system" must be a string, found ${
        JSON.stringify(content.system)
      }`,
    );
    return errors;
  }
  const system = SYSTEMS.find((candidate) => candidate.id === content.system);
  if (system === undefined) {
    errors.push(
      `${fileName}: unknown system ${
        JSON.stringify(content.system)
      }, expected one of ${
        SYSTEMS.map((candidate) => candidate.id).join(", ")
      }`,
    );
    return errors;
  }
  if (fileName !== `${system.id}.json`) {
    errors.push(
      `${fileName}: the file of system "${system.id}" must be named ${system.id}.json`,
    );
  }
  errors.push(...validateFileEnvironments(fileName, system, content));
  if (!Array.isArray(content.games)) {
    errors.push(`${fileName}: "games" must be an array`);
    return errors;
  }
  let previousTitle: string | undefined;
  const seenKeys = new Map<string, string>();
  content.games.forEach((game: unknown, index: number) => {
    const title = isObject(game) && isText(game.title) ? game.title : undefined;
    const label = title === undefined
      ? `${fileName}: game #${index + 1}`
      : `${fileName}: "${title}"`;
    errors.push(...validateGame(system, game, label));
    if (title === undefined) {
      return;
    }
    const key = titleSortKey(title);
    const duplicate = seenKeys.get(key);
    if (duplicate !== undefined) {
      errors.push(`${label}: duplicate title, see "${duplicate}"`);
    } else if (
      previousTitle !== undefined && compareTitles(previousTitle, title) > 0
    ) {
      errors.push(
        `${label}: unsorted, the entry must come before "${previousTitle}"`,
      );
    }
    seenKeys.set(key, title);
    previousTitle = title;
  });
  return errors;
}

/** Checks that the `environments` list of a file matches its system. */
function validateFileEnvironments(
  fileName: string,
  system: SystemDefinition,
  content: Record<string, unknown>,
): string[] {
  const expected = JSON.stringify(system.environments);
  if (system.environments.length === 0) {
    return "environments" in content
      ? [`${fileName}: system "${system.id}" declares no environments`]
      : [];
  }
  if (JSON.stringify(content.environments) !== expected) {
    return [`${fileName}: "environments" must be ${expected}`];
  }
  return [];
}

/**
 * Merges the validated files into the database. The database lists every
 * system of `SYSTEMS` in its order. A system without a file has no games.
 */
function mergeSystems(files: SystemFile[]): Database {
  const systems: DatabaseSystem[] = SYSTEMS.map((system) => {
    const file = files.find((candidate) =>
      candidate.fileName === `${system.id}.json`
    );
    const content = file?.content as { games: Game[] } | undefined;
    return {
      id: system.id,
      name: system.name,
      shortName: system.shortName,
      environments: system.environments,
      games: content?.games ?? [],
    };
  });
  const genres = Object.fromEntries(
    Object.entries(GENRES).map(([genre, names]) => [
      genre,
      { en: genre, ...names },
    ]),
  );
  return { generated: new Date().toISOString(), genres, systems };
}

/** Writes the database as gzip JSON to `DATABASE_PATH` below `outputFolder`. */
async function writeDatabase(
  outputFolder: string,
  database: Database,
): Promise<string> {
  const path = `${outputFolder}/${DATABASE_PATH}`;
  const stream = new Blob([JSON.stringify(database)]).stream()
    .pipeThrough(new CompressionStream("gzip"));
  const bytes = new Uint8Array(await new Response(stream).arrayBuffer());
  await Deno.mkdir(path.slice(0, path.lastIndexOf("/")), { recursive: true });
  await Deno.writeFile(path, bytes);
  return path;
}

/**
 * Copies the static files of the site folder without `build.ts` into
 * `outputFolder` and keeps the folder structure. Copies the logo, the icons
 * and the screenshot of the project into the assets folder of the output.
 * Returns the number of copied files.
 */
async function copyStaticFiles(outputFolder: string): Promise<number> {
  const copies: { source: string; target: string }[] = [];
  const folders = [""];
  while (folders.length > 0) {
    const folder = folders.pop() as string;
    for await (const entry of Deno.readDir(`${SITE_FOLDER}/${folder}`)) {
      const path = folder === "" ? entry.name : `${folder}/${entry.name}`;
      if (entry.name.startsWith(".") || SKIPPED_SITE_FILES.includes(path)) {
        continue;
      }
      if (entry.isDirectory) {
        folders.push(path);
      } else if (entry.isFile) {
        copies.push({
          source: `${SITE_FOLDER}/${path}`,
          target: `${outputFolder}/${path}`,
        });
      }
    }
  }
  const assets = [...PROJECT_ASSETS];
  for await (
    const entry of Deno.readDir(`${PROJECT_FOLDER}/${ARTWORK_FOLDER}`)
  ) {
    if (entry.isFile && ICON_PATTERN.test(entry.name)) {
      assets.push(`${ARTWORK_FOLDER}/${entry.name}`);
    }
  }
  for (const asset of assets) {
    copies.push({
      source: `${PROJECT_FOLDER}/${asset}`,
      target: `${outputFolder}/${OUTPUT_ASSETS_FOLDER}/${
        asset.slice(asset.lastIndexOf("/") + 1)
      }`,
    });
  }
  for (const { source, target } of copies) {
    await Deno.mkdir(target.slice(0, target.lastIndexOf("/")), {
      recursive: true,
    });
    await Deno.copyFile(source, target);
  }
  return copies.length;
}

/** Runs the build with the command line arguments. */
async function main(): Promise<number> {
  const [outputFolder, dataFolder] = Deno.args;
  if (outputFolder === undefined || Deno.args.length > 2) {
    console.error(
      "Usage: deno run --allow-read --allow-write site/build.ts <output folder> [data folder]",
    );
    return 2;
  }
  const folder = dataFolder ?? DEFAULT_DATA_FOLDER;
  const errors: string[] = [];
  const files = await readSystemFiles(folder, errors);
  for (const file of files) {
    errors.push(...validateSystemFile(file));
  }
  if (errors.length > 0) {
    for (const error of errors) {
      console.error(error);
    }
    console.error(`${errors.length} error(s) in the compatibility files`);
    return 1;
  }
  const database = mergeSystems(files);
  const path = await writeDatabase(outputFolder, database);
  const count = database.systems.reduce(
    (sum, system) => sum + system.games.length,
    0,
  );
  console.log(
    `Wrote ${path} with ${count} games of ${database.systems.length} systems, ${files.length} with a data file`,
  );
  let copied: number;
  try {
    copied = await copyStaticFiles(outputFolder);
  } catch (error) {
    console.error(
      `Cannot copy the static files: ${(error as Error).message}`,
    );
    return 1;
  }
  console.log(`Copied ${copied} static files to ${outputFolder}`);
  return 0;
}

if (import.meta.main) {
  Deno.exit(await main());
}
