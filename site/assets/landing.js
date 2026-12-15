/**
 * Latest release lookup of the landing page. Fetches the latest GitHub
 * release, shows its version and publication date and points each download
 * button at the matching release asset. The buttons keep their link to the
 * releases page when the lookup fails or an asset is missing. The texts follow
 * the active language of the website.
 */

import { language, onLanguageChange, renderText, text } from "./i18n.js";

/** The GitHub API endpoint of the latest release. */
const LATEST_RELEASE_URL =
  "https://api.github.com/repos/neetandev/neetan/releases/latest";

/** The prefix every accepted release page and asset URL starts with. */
const RELEASE_URL_PREFIX = "https://github.com/neetandev/neetan/releases/";

/** The time in milliseconds after which the lookup gives up. */
const REQUEST_TIMEOUT = 10000;

/**
 * The download platforms. `pattern` matches the asset name the release
 * workflow uploads. `userAgentPattern` detects a visitor on the platform.
 */
const PLATFORMS = [
  {
    id: "windows",
    pattern: /^neetan-.+-x86_64-pc-windows-msvc\.zip$/,
    userAgentPattern: /windows/i,
  },
  {
    id: "linux",
    pattern: /^neetan-.+-x86_64-linux\.zip$/,
    userAgentPattern: /linux|x11/i,
  },
];

/** The number format of the asset size in megabytes. */
const SIZE_FORMAT = new Intl.NumberFormat("en", {
  maximumFractionDigits: 1,
  minimumFractionDigits: 1,
});

/** Fetches the latest release from the GitHub API and returns its JSON. */
async function fetchLatestRelease() {
  const response = await fetch(LATEST_RELEASE_URL, {
    headers: { Accept: "application/vnd.github+json" },
    signal: AbortSignal.timeout(REQUEST_TIMEOUT),
  });
  if (!response.ok) {
    throw new Error(`GitHub API answered with status ${response.status}`);
  }
  return await response.json();
}

/** Returns whether `url` is a string below the release URL prefix. */
function isReleaseUrl(url) {
  return typeof url === "string" && url.startsWith(RELEASE_URL_PREFIX);
}

/** Formats a size in bytes as megabytes with a no-break space, "21.6 MB". */
function formatSize(bytes) {
  return `${SIZE_FORMAT.format(bytes / 1000000)}\u00a0MB`;
}

/** Shows the version, the publication date and the release notes link. */
function showRelease(release) {
  const summary = document.querySelector("[data-release]");
  const fallback = document.querySelector("[data-release-fallback]");
  const published = new Date(release.published_at);
  if (
    summary === null || typeof release.tag_name !== "string" ||
    Number.isNaN(published.getTime())
  ) {
    return;
  }
  const version = summary.querySelector("[data-release-version]");
  version.textContent = release.tag_name;
  const time = summary.querySelector("[data-release-date]");
  time.dateTime = published.toISOString();
  time.textContent = new Intl.DateTimeFormat(language(), { dateStyle: "long" })
    .format(published);
  renderText(
    summary.querySelector("[data-release-summary]"),
    "landing.download.release",
    { version, date: time },
  );
  if (isReleaseUrl(release.html_url)) {
    summary.querySelector("[data-release-notes]").href = release.html_url;
  }
  summary.hidden = false;
  if (fallback !== null) {
    fallback.hidden = true;
  }
}

/** Points each download button at the asset of its platform. */
function showAssets(release) {
  const assets = Array.isArray(release.assets) ? release.assets : [];
  for (const platform of PLATFORMS) {
    const button = document.querySelector(`[data-download="${platform.id}"]`);
    const detail = document.querySelector(
      `[data-download-detail="${platform.id}"]`,
    );
    const asset = assets.find((candidate) =>
      typeof candidate.name === "string" &&
      platform.pattern.test(candidate.name) &&
      isReleaseUrl(candidate.browser_download_url)
    );
    if (button === null || asset === undefined) {
      continue;
    }
    button.href = asset.browser_download_url;
    if (detail !== null) {
      detail.textContent = Number.isFinite(asset.size)
        ? text("landing.download.asset", {
          name: asset.name,
          size: formatSize(asset.size),
        })
        : asset.name;
    }
  }
}

/** Returns the id of the platform the visitor runs, or undefined. */
function detectPlatform() {
  const platformName = navigator.userAgentData?.platform ?? navigator.platform;
  const text = `${platformName ?? ""} ${navigator.userAgent}`;
  if (/android|iphone|ipad|mac/i.test(text)) {
    return undefined;
  }
  return PLATFORMS.find((platform) => platform.userAgentPattern.test(text))
    ?.id;
}

/**
 * Gives the download button of `platformId` the primary kind and every
 * other download button the secondary kind.
 */
function emphasizePlatform(platformId) {
  if (platformId === undefined) {
    return;
  }
  for (const platform of PLATFORMS) {
    const button = document.querySelector(`[data-download="${platform.id}"]`);
    if (button === null) {
      continue;
    }
    const primary = platform.id === platformId;
    button.classList.toggle("cds--btn--primary", primary);
    button.classList.toggle("cds--btn--secondary", !primary);
  }
}

/** Shows the release and its assets in the active language. */
function showLatestRelease(release) {
  showRelease(release);
  showAssets(release);
}

/** Runs the release lookup. Failures leave the fallback links in place. */
async function main() {
  emphasizePlatform(detectPlatform());
  try {
    const release = await fetchLatestRelease();
    showLatestRelease(release);
    onLanguageChange(() => showLatestRelease(release));
  } catch (error) {
    console.warn("Latest release lookup failed:", error);
  }
}

main();
