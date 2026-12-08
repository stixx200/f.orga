import { useQuery } from '@tanstack/react-query';
import type { Role, User } from '@forga/core-contracts';
import { api } from '@forga/web-sdk';

export const USERS_KEY = ['core', 'users'] as const;
export const ROLES_KEY = ['core', 'roles'] as const;

export function useUsers(enabled = true) {
  return useQuery({ queryKey: USERS_KEY, queryFn: () => api<User[]>('core/users'), enabled });
}

export function useRoles() {
  return useQuery({ queryKey: ROLES_KEY, queryFn: () => api<Role[]>('core/roles') });
}

export interface DepartmentOption {
  id: string;
  name: string;
  /** E.g. `operational`, `youth`, `veterans`, `command`. */
  type?: string;
}

/** Departments of the master data module; empty while the module is not active. */
export function useDepartments() {
  return useQuery({
    queryKey: ['masterdata', 'departments'],
    queryFn: () => api<DepartmentOption[]>('masterdata/departments').catch((): DepartmentOption[] => []),
    staleTime: 5 * 60_000,
  });
}

export interface PersonOption {
  id: string;
  firstName: string;
  lastName: string;
  personnelNumber: string | null;
}

/** Persons of the master data module for linking a user; empty while the module is not active. */
export function usePersons() {
  return useQuery({
    queryKey: ['masterdata', 'persons', 'options'],
    queryFn: () => api<PersonOption[]>('masterdata/persons').catch((): PersonOption[] => []),
    staleTime: 5 * 60_000,
  });
}

export const personLabel = (p: PersonOption) => `${p.lastName}, ${p.firstName}${p.personnelNumber ? ` (${p.personnelNumber})` : ''}`;

/** What the page needs to know to offer the directory (Active Directory) for accounts; `null` where it is not offered. */
export interface DirectoryStatus {
  available: boolean;
  enabled: boolean;
  /** Switched on and complete: accounts can sign in with it. */
  usable: boolean;
  problems: string[];
  mode: 'listed' | 'all';
  serviceAccount: boolean;
  groupSet: boolean;
  domain: string;
  upnSuffix: string;
}

export const DIRECTORY_STATUS_KEY = ['core', 'settings', 'directory', 'status'] as const;

/**
 * The state of the directory for the page of the users and the overview of the sign-in. Only the Rust backend has it:
 * another backend answers 404 (and a user without the right 403): then there is no directory to offer.
 */
export function useDirectoryStatus() {
  return useQuery({
    queryKey: DIRECTORY_STATUS_KEY,
    queryFn: () => api<DirectoryStatus>('core/settings/directory/status').catch(() => null),
    retry: false,
    staleTime: 30_000,
  });
}
