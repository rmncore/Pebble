// Runs before YouTube's own scripts. Network rules cannot remove ads served from YouTube's hosts,
// so the ad list is cut out of the player data, and anything that still plays is skipped.
(() => {
  if (!/(^|\.)youtube(-nocookie)?\.com$/.test(location.hostname)) return;

  const AD_KEYS = ['adPlacements', 'adSlots', 'playerAds', 'adBreakHeartbeatParams'];
  const prune = (data) => {
    if (!data || typeof data !== 'object') return data;
    // Some endpoints wrap the player response in an object or a list.
    for (const item of Array.isArray(data) ? data : [data]) {
      for (const node of [item, item?.playerResponse]) {
        if (node && typeof node === 'object') for (const key of AD_KEYS) delete node[key];
      }
    }
    return data;
  };

  const parse = JSON.parse;
  JSON.parse = function (...args) {
    return prune(parse.apply(this, args));
  };
  const json = Response.prototype.json;
  Response.prototype.json = function (...args) {
    return json.apply(this, args).then(prune);
  };
  // The first video's data is written straight into the page.
  let initial;
  Object.defineProperty(window, 'ytInitialPlayerResponse', {
    configurable: true,
    get: () => initial,
    set: (value) => { initial = prune(value); },
  });

  const sheet = new CSSStyleSheet();
  sheet.replaceSync([
    'ytd-ad-slot-renderer',
    'ytd-rich-item-renderer:has(ytd-ad-slot-renderer)',
    'ytd-in-feed-ad-layout-renderer',
    'ytd-promoted-sparkles-web-renderer',
    'ytd-promoted-video-renderer',
    'ytd-banner-promo-renderer',
    'ytd-statement-banner-renderer',
    'ytd-engagement-panel-section-list-renderer[target-id="engagement-panel-ads"]',
    'ytm-promoted-sparkles-web-renderer',
    '#masthead-ad',
    '#player-ads',
    '.ytp-ad-overlay-container',
  ].map((selector) => `${selector}{display:none!important}`).join(''));
  document.adoptedStyleSheets = [...document.adoptedStyleSheets, sheet];

  let sped = null;
  setInterval(() => {
    const player = document.querySelector('.html5-video-player');
    const video = player?.querySelector('video');
    if (!video) return;
    if (!player.classList.contains('ad-showing')) {
      // The same element plays the real video afterwards.
      if (sped) {
        video.muted = sped.muted;
        video.playbackRate = sped.rate;
        sped = null;
      }
      return;
    }
    sped ??= { muted: video.muted, rate: video.playbackRate };
    video.muted = true;
    video.playbackRate = 16;
    if (Number.isFinite(video.duration)) video.currentTime = video.duration;
    document
      .querySelector('.ytp-skip-ad-button, .ytp-ad-skip-button, .ytp-ad-skip-button-modern')
      ?.click();
  }, 100);
})();
