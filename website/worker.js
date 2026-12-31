// Keep existing bookmarks, including deep links and query strings.
export default {
  fetch(request, env) {
    const url = new URL(request.url);
    if (url.hostname === "onedrive-fuse.ocdi.au") {
      url.hostname = "pilvora.ocdi.au";
      url.protocol = "https:";
      return Response.redirect(url, 301);
    }
    return env.ASSETS.fetch(request);
  },
};
