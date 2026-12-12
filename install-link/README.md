# prs.adityav.au

The short install link for Prestissimo: `irm prs.adityav.au | iex` in PowerShell. This Cloudflare
Worker serves the latest release's `install.ps1` to PowerShell and sends browsers to the GitHub
page. Plain http is redirected to https. Deploy with `npx wrangler deploy` from this folder (the
`adityav.au` zone must be in the same Cloudflare account).
