import { page } from 'vitest/browser';
import { describe, expect, it } from 'vitest';
import { fakeApi } from '$lib/test/api';
import { renderWithQuery } from '$lib/test/render';
import { SECRET_MASK } from '$lib/ui/secretMask';

import type { AdvancedSettings } from './advanced-settings-types';
import SettingsCovers from './SettingsCovers.svelte';

const READ = 'GET /api/v3/settings/advanced';
const SAVE = 'PUT /api/v3/settings/advanced';

const stored: AdvancedSettings = {
	audiodb_api_key: SECRET_MASK,
	audiodb_enabled: true,
	audiodb_name_search_fallback: false,
	deezer_covers_enabled: true,
	direct_remote_images_enabled: true,
	discogs_covers_enabled: true,
	discogs_token: SECRET_MASK,
	ignored_releases_retention_days: 365,
	prefer_local_cover_art: true,
	request_history_retention_days: 180,
	store_prune_interval_hours: 6
};

describe('SettingsCovers', () => {
	it('saves the switch off with every other advanced value and the key masks', async () => {
		const api = fakeApi({ [READ]: stored, [SAVE]: ({ body }) => body as AdvancedSettings });
		await renderWithQuery(SettingsCovers, {});

		const local = page.getByRole('checkbox', { name: 'Prefer local cover art' });
		await expect.element(local).toBeChecked();
		await local.click();
		await expect.element(page.getByRole('button', { name: 'Save' })).toBeEnabled();
		await page.getByRole('button', { name: 'Save' }).click();
		await expect.element(page.getByText('Saved.', { exact: true })).toBeVisible();

		const body = api.calls(SAVE)[0].body as AdvancedSettings;
		expect(body).toEqual({ ...stored, prefer_local_cover_art: false });
		expect(body.audiodb_api_key).toBe(SECRET_MASK);
		expect(body.discogs_token).toBe(SECRET_MASK);
	});

	it('turns a stand-in source off and saves a new Discogs token', async () => {
		const api = fakeApi({
			[READ]: { ...stored, discogs_token: '' },
			[SAVE]: ({ body }) => ({ ...(body as AdvancedSettings), discogs_token: SECRET_MASK })
		});
		await renderWithQuery(SettingsCovers, {});

		await page.getByRole('checkbox', { name: 'Covers from Deezer' }).click();
		await page.getByRole('textbox', { name: 'Discogs access token' }).fill('fresh');
		await page.getByRole('button', { name: 'Save' }).click();
		await expect.element(page.getByText('Saved.', { exact: true })).toBeVisible();

		expect(api.calls(SAVE)[0].body).toEqual({
			...stored,
			deezer_covers_enabled: false,
			discogs_token: 'fresh'
		});
		await expect
			.element(page.getByText('A value is saved. Leave this as it is to keep it.'))
			.toBeVisible();
	});
});
