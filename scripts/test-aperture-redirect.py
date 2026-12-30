#!/usr/bin/env python3
"""Verify old SPA links preserve observer fragments when leaving for Pages."""
import asyncio
import json
from playwright.async_api import async_playwright, expect

from ui_harness import serve_dist

DESTINATION = "https://meawoppl.github.io/agent-portal/"


async def main():
    with serve_dist(spa_prefixes=("/aperture",)) as base:
        async with async_playwright() as p:
            browser = await p.chromium.launch()
            page = await browser.new_page()

            async def api(route):
                data = {}
                if route.request.url.endswith("/api/auth/me"):
                    data = dict(
                        id="00000000-0000-4000-8000-000000000001",
                        email="test@example.test",
                        name="Test",
                        is_admin=False,
                    )
                elif route.request.url.endswith("/api/portal-connections"):
                    data = dict(connections=[])
                await route.fulfill(
                    content_type="application/json", body=json.dumps(data)
                )

            await page.route("**/api/**", api)
            await page.route(
                DESTINATION + "**",
                lambda route: route.fulfill(
                    body="<h1>External exhibit</h1>", content_type="text/html"
                ),
            )
            for fragment in ("", "#observer-viewer", "#observer-editor"):
                await page.goto(f"{base}/aperture{fragment}")
                await expect(page).to_have_url(DESTINATION + fragment)
                await expect(
                    page.get_by_role("heading", name="External exhibit")
                ).to_be_visible()
            await browser.close()
            print("PASS legacy SPA redirect and both observer roles")


if __name__ == "__main__":
    asyncio.run(main())
