import { page } from 'vitest/browser';
import { afterEach, beforeEach, describe, expect, it } from 'vitest';

import { toAuthUser } from '$lib/features/auth/queries/types';
import { authStore } from '$lib/stores/authStore.svelte';
import { fakeApi, type RouteData } from '$lib/test/api';
import { renderWithQuery } from '$lib/test/render';
import { SECRET_MASK } from '$lib/ui/secretMask';
import SettingsMetadata from './SettingsMetadata.svelte';

type Advanced = RouteData<'GET /api/v3/settings/advanced'>;

const ADVANCED: Advanced = {
	audiodb_api_key: SECRET_MASK,
	audiodb_enabled: true,
	audiodb_name_search_fallback: false,
	deezer_covers_enabled: true,
	direct_remote_images_enabled: true,
	discogs_covers_enabled: true,
	discogs_token: '',
	ignored_releases_retention_days: 365,
	prefer_local_cover_art: true,
	request_history_retention_days: 180,
	store_prune_interval_hours: 6
};

const LOADING = () => new Promise<never>(() => {});

beforeEach(() => {
	authStore.setUser(
		toAuthUser({
			id: 'admin-1',
			display_name: 'Ada',
			role: 'admin',
			email: null,
			avatar_url: null,
			username: 'ada',
			username_display: 'Ada'
		})
	);
});

afterEach(() => authStore.clear());

describe('Settings > Metadata', () => {
	it('saves its two rows of the advanced record in one request', async () => {
		const api = fakeApi({
			'GET /api/v3/settings/advanced': ADVANCED,
			'PUT /api/v3/settings/advanced': ({ body }) => body as Advanced,
			'GET /api/v3/settings/library': LOADING,
			'GET /api/v3/settings/musicbrainz': LOADING,
			'GET /api/v3/settings/lyrics': { enabled: true }
		});
		await renderWithQuery(SettingsMetadata, {});

		await page.getByRole('button', { name: 'Artist images', exact: true }).click();
		await page.getByRole('checkbox', { name: 'Search by name when the ID finds nothing' }).click();
		await page.getByRole('checkbox', { name: 'Local covers first' }).click();
		await expect
			.element(page.getByText('Unsaved: Artist images, Local covers first'))
			.toBeVisible();
		await page.getByRole('button', { name: 'Save', exact: true }).click();

		await expect.poll(() => api.calls('PUT /api/v3/settings/advanced').length).toBe(1);
		expect(api.calls('PUT /api/v3/settings/advanced')[0].body).toEqual({
			...ADVANCED,
			audiodb_name_search_fallback: true,
			prefer_local_cover_art: false
		});
	});

	it('turns a stand-in cover source off and saves a new Discogs token', async () => {
		const api = fakeApi({
			'GET /api/v3/settings/advanced': ADVANCED,
			'PUT /api/v3/settings/advanced': ({ body }) => ({
				...(body as Advanced),
				discogs_token: SECRET_MASK
			}),
			'GET /api/v3/settings/library': LOADING,
			'GET /api/v3/settings/musicbrainz': LOADING,
			'GET /api/v3/settings/lyrics': { enabled: true }
		});
		await renderWithQuery(SettingsMetadata, {});

		await page.getByRole('button', { name: 'Missing covers', exact: true }).click();
		await page.getByRole('checkbox', { name: 'Covers from Deezer' }).click();
		await page.getByRole('textbox', { name: 'Discogs access token' }).fill('fresh');
		await expect.element(page.getByText('Unsaved: Missing covers')).toBeVisible();
		await page.getByRole('button', { name: 'Save', exact: true }).click();

		await expect.poll(() => api.calls('PUT /api/v3/settings/advanced').length).toBe(1);
		expect(api.calls('PUT /api/v3/settings/advanced')[0].body).toEqual({
			...ADVANCED,
			deezer_covers_enabled: false,
			discogs_token: 'fresh'
		});
		await expect
			.element(page.getByText('A value is saved. Leave this as it is to keep it.').last())
			.toBeVisible();
	});
});
