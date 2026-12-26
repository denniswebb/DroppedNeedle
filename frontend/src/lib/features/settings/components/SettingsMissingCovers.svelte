<!--
	Covers from Deezer and Discogs, for albums no other source has one for: the
	Missing covers row on Settings > Metadata. Its fields are part of the
	advanced record, whose form the page holds and shares with Artist images.
-->
<script lang="ts">
	import QueryBoundary from '$lib/ui/QueryBoundary.svelte';
	import SecretField from '$lib/ui/SecretField.svelte';
	import ToggleRow from '$lib/ui/ToggleRow.svelte';
	import { SECRET_MASK } from '$lib/ui/secretMask';
	import type { SettingsSection } from '$lib/ui/settingsSection.svelte';
	import type { AdvancedSettings } from './advanced-settings-types';

	let { section }: { section: SettingsSection<AdvancedSettings> } = $props();
</script>

<QueryBoundary query={section} what="the missing cover settings">
	{#snippet children(draft)}
		<div class="flex flex-col gap-4">
			<ToggleRow
				label="Covers from Deezer"
				description="Look on Deezer when no other source has a cover. Only a release MusicBrainz links to, or one with the same artist, title and a track in common, is used. Needs no account."
				bind:checked={draft.deezer_covers_enabled}
			/>
			<ToggleRow
				label="Covers from Discogs"
				description="Look on Discogs last, matched the same way. Skipped while no access token is saved."
				bind:checked={draft.discogs_covers_enabled}
			/>
			<SecretField
				label="Discogs access token"
				mask={SECRET_MASK}
				placeholder="Enter access token"
				help="A personal access token from your Discogs account, under Settings > Developers. MusicBrainz contributions use it too."
				bind:value={draft.discogs_token}
				error={section.fieldError('discogs_token', 'Discogs access token')}
			/>
		</div>
	{/snippet}
</QueryBoundary>
