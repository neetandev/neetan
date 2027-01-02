/** The language of the texts that a language file lacks. */
const FALLBACK = "en";

/** Returns the texts of a language file. The keys are `section.key`. */
function parseTexts(source) {
  const texts = new Map();
  let section = "";
  for (const line of source.split("\n")) {
    const [, header, key, value] =
      line.match(/^\s*(?:\[(.+)\]|([^;=\s]+)\s*=\s*(.*?))\s*$/) ?? [];
    if (header) section = header;
    else if (key) texts.set(`${section}.${key}`, value);
  }
  return texts;
}

/** Returns the forms of a language tag from the most exact one to the language alone. The script comes before the region. */
function tagForms(tag) {
  const { language, script, region } = new Intl.Locale(tag);
  const forms = [
    [language, script, region],
    [language, script],
    [language, region],
    [language],
  ];
  const isComplete = (form) => form.every(Boolean);
  return [tag, ...forms.filter(isComplete).map((form) => form.join("-"))];
}

/**
 * Returns the tag of the language file for the `preferred` language tags. Each line of `index` holds the tag of a file
 * and the further tags that the file covers.
 */
function selectLanguage(preferred, index) {
  const files = index.trim().split("\n").map((line) => line.split(" "));
  for (const form of preferred.flatMap(tagForms)) {
    const isForm = (tag) => tag.toLowerCase() === form.toLowerCase();
    const file = files.find(([tag]) => isForm(tag)) ??
      files.find((tags) => tags.some(isForm));
    if (file) return file[0];
  }
  return FALLBACK;
}

/**
 * Loads the texts for the language of the browser and writes them into the page. Returns a function that gives the
 * text of a key with its placeholders filled from `values`.
 */
export async function loadTexts() {
  const load = async (file) =>
    (await fetch(new URL(file, import.meta.url))).text();
  const tag = selectLanguage(
    navigator.languages,
    await load("languages.txt"),
  );
  const [own, fallback] = await Promise.all(
    [tag, FALLBACK].map(async (tag) => parseTexts(await load(`${tag}.ini`))),
  );
  const text = (key, values = {}) =>
    (own.get(key) || fallback.get(key))
      .replace(/\{([a-z0-9-]+)\}/g, (_, name) => values[name]);

  document.documentElement.lang = tag;
  for (const element of document.querySelectorAll("[data-text]")) {
    element.textContent = text(element.dataset.text);
  }
  return text;
}
