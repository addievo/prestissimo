// prs.adityav.au: `irm prs.adityav.au | iex` installs Prestissimo. PowerShell gets the latest
// release's install.ps1 (which downloads the release, checks its SHA-256 and installs); a browser
// is sent to the project page. Plain http is redirected to https before anything is served.
const SCRIPT = "https://github.com/addievo/prestissimo/releases/latest/download/install.ps1";
const PAGE = "https://github.com/addievo/prestissimo";

export default {
  async fetch(request) {
    const url = new URL(request.url);
    if (url.protocol === "http:") {
      url.protocol = "https:";
      return Response.redirect(url.toString(), 301);
    }
    if (request.method !== "GET" && request.method !== "HEAD") {
      return new Response("Method not allowed", { status: 405, headers: { allow: "GET, HEAD" } });
    }
    if ((request.headers.get("accept") || "").includes("text/html")) {
      return Response.redirect(PAGE, 302);
    }
    const upstream = await fetch(SCRIPT, { cf: { cacheTtl: 300, cacheEverything: true } });
    if (!upstream.ok) {
      return new Response(
        `Write-Host 'The Prestissimo installer is not reachable right now (HTTP ${upstream.status}). Try again in a minute.' -ForegroundColor Red\n`,
        { status: 502, headers: { "content-type": "text/plain; charset=utf-8" } },
      );
    }
    return new Response(upstream.body, {
      headers: {
        "content-type": "text/plain; charset=utf-8",
        "cache-control": "public, max-age=300",
        "x-content-type-options": "nosniff",
      },
    });
  },
};
