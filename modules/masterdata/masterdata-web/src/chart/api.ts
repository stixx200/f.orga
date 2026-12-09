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

export const saveChart = (definition: ChartDefinition) => send<{ definition: ChartDefinition }>('PUT', 'masterdata/organization-chart', { definition });
export const deleteChart = () => send('DELETE', 'masterdata/organization-chart');
