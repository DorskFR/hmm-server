<script lang="ts">
	import { Badge } from '@dorsk/tsumikit';
	import { HAS_TICKET, statusLabel, statusTone } from '../labels.ts';

	let {
		status,
		ticket = null,
		size = 'sm',
	}: { status: string; ticket?: string | null; size?: 'xs' | 'sm' | 'md' } = $props();
</script>

<Badge tone={statusTone(status)} dot {size}>
	{status === 'triaged' && ticket ? HAS_TICKET : statusLabel(status)}
</Badge>
