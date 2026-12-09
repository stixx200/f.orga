import { useQuery } from '@tanstack/react-query';
import { type ChartDefinition, type OrganizationChartResponse } from '@forga/masterdata-contracts';
import { api, send } from '@forga/web-sdk';

export const CHART_KEY = ['masterdata', 'organization-chart'] as const;

export function useOrganizationChart(on?: string) {
  return useQuery({
    queryKey: [...CHART_KEY, on ?? 'today'],
    queryFn: () => api<OrganizationChartResponse>(on ? `masterdata/organization-chart?on=${encodeURIComponent(on)}` : 'masterdata/organization-chart'),
  });
}

/** `version` is the one of the last read: somebody else saved in between -> 409 (`conflict.stale`). */
export const saveChart = (definition: ChartDefinition, version: number) => send<{ definition: ChartDefinition }>('PUT', 'masterdata/organization-chart', { definition, version });
export const deleteChart = () => send('DELETE', 'masterdata/organization-chart');
