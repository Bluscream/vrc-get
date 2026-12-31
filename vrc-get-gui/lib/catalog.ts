/*
 * Copyright (c) 2023 anatawa12 and other contributors
 * SPDX-License-Identifier: MPL-2.0
 *
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org.
 */

import { commands, type TauriRemoteRepositoryInfo } from "@/lib/bindings";

export const VRC_GET_CATALOG_URL =
	"https://raw.githubusercontent.com/vrc-get/vrc-get/master/repositories.alcomrepositories";

export const VPM_CATALOG_URL =
	"https://raw.githubusercontent.com/kurotu/vpm-catalog/master/repositories.txt";

export type CatalogRepositoryEntry = {
	url: string;
	name: string;
	id?: string;
	nsfw?: boolean;
};

function formatUrlToName(url: string): string {
	try {
		const parsed = new URL(url);
		const path = parsed.pathname.replace(
			/\/index\.json|\/vpm\.json|\/repos\.json|\/main\.json|\/$/,
			"",
		);
		if (path.length > 1) {
			const parts = path.split("/").filter(Boolean);
			if (parts.length > 0) {
				const last = parts[parts.length - 1];
				return last.charAt(0).toUpperCase() + last.slice(1);
			}
		}
		return parsed.hostname;
	} catch (_e) {
		return url;
	}
}

export async function fetchCatalogEntries(): Promise<CatalogRepositoryEntry[]> {
	const map = new Map<string, CatalogRepositoryEntry>();

	// 1. Fetch vpm-catalog repositories.txt feed
	try {
		const res = await fetch(VPM_CATALOG_URL);
		if (res.ok) {
			const text = await res.text();
			text
				.split("\n")
				.map((line) => line.trim())
				.filter((line) => line.length > 0 && !line.startsWith("#"))
				.forEach((u) => {
					const normUrl = u.toLowerCase();
					if (!map.has(normUrl)) {
						map.set(normUrl, {
							url: u,
							name: formatUrlToName(u),
						});
					}
				});
		}
	} catch (e) {
		console.warn("Failed to fetch vpm-catalog feed:", e);
	}

	// 2. Fetch vrc-get repositories.txt feed
	try {
		const res = await fetch(VRC_GET_CATALOG_URL);
		if (res.ok) {
			const text = await res.text();
			text
				.split("\n")
				.map((line) => line.trim())
				.filter((line) => line.length > 0 && !line.startsWith("#"))
				.forEach((u) => {
					const normUrl = u.toLowerCase();
					if (!map.has(normUrl)) {
						map.set(normUrl, {
							url: u,
							name: formatUrlToName(u),
						});
					}
				});
		}
	} catch (e) {
		console.warn("Failed to fetch vrc-get catalog feed:", e);
	}

	return Array.from(map.values());
}

// Returns null if the repository is not available, or not on a public https server.
export async function downloadCatalogRepoInfo(
	url: string,
): Promise<TauriRemoteRepositoryInfo | null> {
	try {
		return await commands.environmentFetchRepositoryInfo(url);
	} catch (e) {
		console.error(`Failed to download repository info for ${url}:`, e);
		return null;
	}
}
