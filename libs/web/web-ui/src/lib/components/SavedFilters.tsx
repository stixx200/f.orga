import { ActionIcon, Badge, Button, Group, Indicator, Popover, ScrollArea, Stack, Text, TextInput, Tooltip, UnstyledButton, VisuallyHidden } from '@mantine/core';
import { IconBookmarks, IconCheck, IconFilterOff, IconTrash } from '@tabler/icons-react';
import { useRef, useState } from 'react';
import { findByName, MAX_FILTER_NAME_LENGTH, MAX_SAVED_FILTERS, sameJson, useSavedFilters, useTranslation, type SavedFilter } from '@forga/web-sdk';
import { notifySuccess } from './useAction';

/**
 * The two small tools beside the filters of a list page: "reset filters" (active while the filters differ from the
 * defaults) and the menu of saved filters. A saved filter is restored with one click, removed with the bin (after a
 * short question) and made from the filters as they are set now. Saved in this browser, for the user and the page.
 */
export function SavedFilters({
  pageKey,
  values,
  changed,
  onReset,
  onApply,
}: {
  /** Unique key of the page, e.g. `equipment.items`. */
  pageKey: string;
  /** The filter values as the page keeps them (`useStoredFilters`). */
  values: Record<string, unknown>;
  changed: boolean;
  onReset: () => void;
  onApply: (values: Record<string, unknown>) => void;
}) {
  const { t } = useTranslation('common');
  const { filters, save, remove, reload, available } = useSavedFilters(pageKey);
  const [opened, setOpened] = useState(false);
  const [name, setName] = useState('');
  const [error, setError] = useState<string | null>(null);
  const [asking, setAsking] = useState<string | null>(null);
  const [replacing, setReplacing] = useState(false);

  // Focus moves on when the control that had it goes away (a focus lost to the page body helps nobody using the keyboard).
  const dropdown = useRef<HTMLDivElement>(null);
  const focusSoon = (selector: string) => requestAnimationFrame(() => dropdown.current?.querySelector<HTMLElement>(selector)?.focus());

  const open = () => {
    // Another tab may have saved or removed filters meanwhile.
    reload();
    setOpened(true);
  };

  const close = () => {
    setOpened(false);
    setAsking(null);
    setReplacing(false);
    setError(null);
  };

  const submit = (overwrite: boolean) => {
    if (!changed) return setError(t('filters.nothingToSave'));
    const result = save(name, values, overwrite);
    if (result.ok) {
      notifySuccess(t('filters.savedDone'));
      setName('');
      return close();
    }
    if (result.error === 'exists') return setReplacing(true);
    setReplacing(false);
    setError(result.error === 'limit' ? t('filters.limit', { max: MAX_SAVED_FILTERS }) : result.error === 'storage' ? t('filters.storageFailed') : null);
  };

  const apply = (filter: SavedFilter) => {
    onApply(filter.values);
    close();
  };

  const cancelAsking = () => {
    const id = asking;
    setAsking(null);
    if (id) focusSoon(`[data-filter-remove="${id}"]`);
  };

  const confirmRemove = (filter: SavedFilter) => {
    const index = filters.findIndex((f) => f.id === filter.id);
    const next = filters[index + 1] ?? filters[index - 1];
    remove(filter.id);
    setAsking(null);
    notifySuccess(t('filters.removed'));
    focusSoon(next ? `[data-filter-apply="${next.id}"]` : '[data-filter-name]');
  };

  // The saved filter that is set now is named beside the icons, so it is visible with the menu closed too.
  const active = changed ? filters.find((f) => sameJson(f.values, values) || sameJson({ ...values, ...f.values }, values)) : undefined;
  const existing = replacing ? findByName(filters, name) : undefined;

  return (
    <Group gap={4} wrap="nowrap" className="forga-saved-filters" data-saved-filters={pageKey}>
      {active && <Badge variant="light" color="gray" size="lg" radius="sm" maw={180} title={active.name} style={{ textTransform: 'none' }}>{active.name}</Badge>}
      <Tooltip label={t('filters.reset')} withArrow>
        <ActionIcon variant="subtle" color="gray" size="lg" aria-label={t('filters.reset')} aria-disabled={!changed} data-disabled={!changed || undefined} onClick={() => changed && onReset()}>
          <IconFilterOff size={18} />
        </ActionIcon>
      </Tooltip>
      <Popover opened={opened} onChange={(next) => (next ? open() : close())} position="bottom-end" width="min(340px, calc(100vw - 32px))" shadow="md" withArrow trapFocus returnFocus closeOnEscape={!asking}>
        <Popover.Target>
          <Tooltip label={t('filters.saved')} withArrow disabled={opened}>
            <Indicator label={filters.length} size={16} color="gray" offset={4} disabled={filters.length === 0}>
              <ActionIcon variant="subtle" color="gray" size="lg" aria-label={t('filters.saved')} aria-haspopup="dialog" aria-expanded={opened} onClick={() => (opened ? close() : open())}>
                <IconBookmarks size={18} />
              </ActionIcon>
            </Indicator>
          </Tooltip>
        </Popover.Target>
        <Popover.Dropdown ref={dropdown} role="dialog" aria-label={t('filters.saved')} onKeyDown={(event) => { if (event.key === 'Escape' && asking) { event.stopPropagation(); cancelAsking(); } }}>
          <Stack gap="sm">
            <Text fw={700} size="sm">{t('filters.saved')}</Text>
            {!available && <Text size="sm" c="dimmed">{t('filters.unavailable')}</Text>}
            {available && filters.length === 0 && <Text size="sm" c="dimmed">{t('filters.none')}</Text>}
            {filters.length > 0 && (
              <ScrollArea.Autosize mah="40vh" type="auto" offsetScrollbars>
              <Stack gap={2} role="list">
                {filters.map((filter) => {
                  const current = sameJson(filter.values, values) || sameJson({ ...values, ...filter.values }, values);
                  return (
                    <Group key={filter.id} gap={4} wrap="nowrap" justify="space-between" role="listitem">
                      {asking === filter.id ? (
                        <>
                          <Text size="sm" style={{ flex: 1, minWidth: 0 }} lineClamp={2}>{t('filters.removeAsk', { name: filter.name })}</Text>
                          <Button size="compact-xs" color="red" onClick={() => confirmRemove(filter)}>{t('filters.removeYes')}</Button>
                          <Button size="compact-xs" variant="default" data-autofocus onClick={cancelAsking}>{t('filters.removeNo')}</Button>
                        </>
                      ) : (
                        <>
                          <UnstyledButton onClick={() => apply(filter)} aria-label={t('filters.apply', { name: filter.name })} title={filter.name} data-filter-apply={filter.id} style={{ flex: 1, minWidth: 0, padding: '6px 8px', borderRadius: 4 }}>
                            <Group gap={6} wrap="nowrap">
                              <Text size="sm" fw={current ? 700 : 500} truncate>{filter.name}</Text>
                              {current && (
                                <>
                                  <IconCheck size={14} aria-hidden />
                                  <VisuallyHidden>{t('filters.isCurrent')}</VisuallyHidden>
                                </>
                              )}
                            </Group>
                          </UnstyledButton>
                          <Tooltip label={t('filters.remove', { name: filter.name })} withArrow>
                            <ActionIcon variant="subtle" color="gray" aria-label={t('filters.remove', { name: filter.name })} data-filter-remove={filter.id} onClick={() => { setAsking(filter.id); focusSoon('[data-autofocus]'); }}>
                              <IconTrash size={16} />
                            </ActionIcon>
                          </Tooltip>
                        </>
                      )}
                    </Group>
                  );
                })}
              </Stack>
              </ScrollArea.Autosize>
            )}
            {available && (
              <form
                onSubmit={(event) => {
                  event.preventDefault();
                  submit(replacing);
                }}
              >
                <Stack gap={6}>
                  <TextInput
                    size="sm"
                    label={t('filters.saveCurrent')}
                    placeholder={t('filters.namePlaceholder')}
                    aria-label={t('filters.name')}
                    data-filter-name
                    value={name}
                    maxLength={MAX_FILTER_NAME_LENGTH}
                    onChange={(event) => {
                      setName(event.currentTarget.value);
                      setReplacing(false);
                      setError(null);
                    }}
                    error={error}
                    description={!changed ? t('filters.nothingToSave') : name.length >= MAX_FILTER_NAME_LENGTH - 10 ? `${name.length}/${MAX_FILTER_NAME_LENGTH}` : undefined}
                  />
                  {replacing && existing && <Text size="xs" c="orange.8" role="status">{t('filters.exists', { name: existing.name })}</Text>}
                  <Button type="submit" size="compact-md" disabled={!name.trim() || !changed} variant={replacing ? 'filled' : 'default'}>
                    {replacing ? t('filters.replace') : t('filters.save')}
                  </Button>
                </Stack>
              </form>
            )}
            <Text size="xs" c="dimmed">{t('filters.hint')}</Text>
          </Stack>
        </Popover.Dropdown>
      </Popover>
    </Group>
  );
}
