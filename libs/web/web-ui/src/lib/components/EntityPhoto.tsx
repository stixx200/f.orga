import { Anchor, Button, Group, Image, Loader, Menu, SimpleGrid, Stack, Text, TextInput, UnstyledButton } from '@mantine/core';
import { IconCamera, IconDots, IconLink, IconSearch, IconSparkles, IconTrash, IconUpload } from '@tabler/icons-react';
import { useQuery } from '@tanstack/react-query';
import { type ReactNode, useRef, useState } from 'react';
import type { Attachment, AttachmentCapabilities, AttachmentSource, ImageCandidate } from '@forga/core-contracts';
import { api, apiUrl, send, upload, useTranslation } from '@forga/web-sdk';
import { attachmentsKey } from './Attachments';
import { ConfirmDialog, ResponsiveDialog } from './Dialogs';
import { useAction } from './useAction';

const ACCEPT = 'image/png,image/jpeg,image/webp';
const query = (type: string, id: string) => `type=${encodeURIComponent(type)}&id=${encodeURIComponent(id)}`;

const photosKey = (type: string) => ['core', 'attachments', type, 'photos'] as const;

/** The first photo of every record of an owner type, by record id (for thumbnails in tables). */
export function usePhotoIndex(type: string, path = `core/attachments/photos?type=${encodeURIComponent(type)}`): Map<string, string> {
  const { data } = useQuery({ queryKey: photosKey(type), queryFn: () => api<{ ownerId: string; id: string }[]>(path), staleTime: 60_000 });
  return new Map((data ?? []).map((row) => [row.ownerId, row.id]));
}

/** Small photo in front of a table cell; nothing when the record has none. */
export function PhotoThumb({ photos, id, size = 36 }: { photos: Map<string, string>; id: string; size?: number }) {
  const photo = photos.get(id);
  if (!photo) return <div style={{ width: size, height: size, flex: 'none' }} aria-hidden />;
  return <Image src={apiUrl(`core/attachments/${photo}/file`)} alt="" w={size} h={size} fit="cover" radius="sm" loading="lazy" decoding="async" style={{ flex: 'none' }} />;
}

/** What the instance offers for photos (`FORGA_IMAGE_SEARCH`); search and automatic mode are hidden when it is off. */
export function useAttachmentCapabilities(): AttachmentCapabilities {
  const { data } = useQuery({ queryKey: ['core', 'attachments', 'capabilities'], queryFn: () => api<AttachmentCapabilities>('core/attachments/capabilities'), staleTime: 5 * 60_000 });
  return data ?? { imageSearch: false };
}

const link = (href: string | null, text: string) => (href && /^https?:\/\//i.test(href) ? <Anchor href={href} target="_blank" rel="noopener noreferrer" size="xs">{text}</Anchor> : text);

/** Opens the file dialog of a hidden input. */
function pick(input: HTMLInputElement | null): void {
  if (input) {
    input.value = '';
    input.click();
  }
}

/** Creator, licence and source link of a photo found on the internet. */
export function PhotoAttribution({ source }: { source: AttachmentSource }) {
  const { t } = useTranslation('common');
  const parts: ReactNode[] = [];
  if (source.title) parts.push(link(source.sourceUrl, source.title));
  if (source.creator) parts.push(t('photo.by', { creator: source.creator }));
  if (source.license) parts.push(link(source.licenseUrl, source.license));
  if (!source.title && source.sourceUrl) parts.push(link(source.sourceUrl, t('photo.source')));
  if (!parts.length) return null;
  return (
    <Text size="xs" c="dimmed" ta="center" maw={260}>
      {parts.map((part, i) => (
        <span key={i}>{i > 0 && ' · '}{part}</span>
      ))}
    </Text>
  );
}

function SearchDialog({ type, id, q, onClose }: { type: string; id: string; q: string; onClose: () => void }) {
  const { t } = useTranslation('common');
  const [text, setText] = useState(q);
  const [submitted, setSubmitted] = useState(q);
  const key = attachmentsKey(type, id);
  const results = useQuery({
    queryKey: ['core', 'attachments', 'image-search', type, id, submitted],
    queryFn: () => api<ImageCandidate[]>(`core/attachments/image-search?${query(type, id)}&q=${encodeURIComponent(submitted)}`),
    enabled: submitted.trim().length >= 2,
    retry: false,
    staleTime: 5 * 60_000,
  });
  const apply = useAction(
    ({ thumbnail: _thumbnail, width: _width, height: _height, ...request }: ImageCandidate) => send<Attachment>('POST', `core/attachments/image-search/apply?${query(type, id)}`, request),
    { success: t('photo.added'), invalidate: [key, photosKey(type)], onSuccess: onClose },
  );
  return (
    <ResponsiveDialog opened onClose={onClose} title={t('photo.searchTitle')} size="xl" actions={<Button variant="default" onClick={onClose}>{t('actions.close')}</Button>}>
      <form
        onSubmit={(e) => {
          e.preventDefault();
          setSubmitted(text.trim());
        }}
      >
        <Group align="flex-end" gap="xs" wrap="nowrap">
          <TextInput style={{ flex: 1 }} label={t('photo.searchTerm')} value={text} onChange={(e) => setText(e.currentTarget.value)} maxLength={200} data-autofocus />
          <Button type="submit" disabled={text.trim().length < 2}>{t('actions.search')}</Button>
        </Group>
      </form>
      <Text size="xs" c="dimmed">{t('photo.searchPrivacy')}</Text>
      {results.isFetching && <Loader size="sm" aria-label={t('photo.searching')} role="status" />}
      {results.error && <Text size="sm" c="red">{t('photo.searchFailed')}</Text>}
      {results.data && results.data.length === 0 && !results.isFetching && <Text size="sm" c="dimmed" role="status">{t('photo.noResults')}</Text>}
      <SimpleGrid cols={{ base: 2, sm: 3, md: 4 }} spacing="sm">
        {results.data?.map((candidate, index) => (
          <UnstyledButton key={candidate.imageUrl} onClick={() => apply.mutate(candidate)} disabled={apply.isPending} aria-label={t('photo.choose', { title: candidate.title || t('photo.untitled', { n: index + 1, count: results.data.length }) })}>
            <Stack gap={4}>
              <Image src={candidate.thumbnail} alt="" h={120} fit="contain" radius="sm" bg="var(--mantine-color-gray-1)" />
              <Text size="xs" c="dimmed" lineClamp={2}>{[candidate.creator, candidate.license].filter(Boolean).join(' · ')}</Text>
            </Stack>
          </UnstyledButton>
        ))}
      </SimpleGrid>
    </ResponsiveDialog>
  );
}

function UrlDialog({ type, id, onClose }: { type: string; id: string; onClose: () => void }) {
  const { t } = useTranslation('common');
  const [url, setUrl] = useState('');
  const add = useAction(() => send<Attachment>('POST', `core/attachments/from-url?${query(type, id)}`, { url }), { success: t('photo.added'), invalidate: [attachmentsKey(type, id), photosKey(type)], onSuccess: onClose });
  return (
    <ResponsiveDialog
      opened
      onClose={onClose}
      title={t('photo.fromUrl')}
      actions={
        <>
          <Button variant="default" onClick={onClose}>{t('actions.cancel')}</Button>
          <Button loading={add.isPending} disabled={!/^https?:\/\/\S+$/i.test(url.trim())} onClick={() => add.mutate(undefined)}>{t('photo.load')}</Button>
        </>
      }
    >
      <TextInput label={t('photo.urlLabel')} placeholder="https://" value={url} onChange={(e) => setUrl(e.currentTarget.value)} maxLength={2048} data-autofocus />
      <Text size="xs" c="dimmed">{t('photo.urlHint')}</Text>
    </ResponsiveDialog>
  );
}

/**
 * One photo of a record (the first image attachment, owner type registered with `max: 1`). `editable` adds the ways
 * to set it: file, camera, address, search on the internet and automatic mode. `searchQuery` is the search text from
 * the record's data (never personal data). Photos from the internet show author, licence and source below.
 */
export function EntityPhoto({
  type,
  id,
  editable = false,
  size = 160,
  searchQuery,
  label,
  fallback,
}: {
  type: string;
  id: string;
  editable?: boolean;
  size?: number;
  searchQuery?: string;
  label?: string;
  /** Record whose photo is shown (marked as inherited) while this record has none of its own. */
  fallback?: { type: string; id: string };
}) {
  const { t } = useTranslation('common');
  const capabilities = useAttachmentCapabilities();
  const key = attachmentsKey(type, id);
  const { data = [] } = useQuery({ queryKey: key, queryFn: () => api<Attachment[]>(`core/attachments?${query(type, id)}`) });
  const photo = data.find((a) => a.contentType.startsWith('image/'));
  const inheritedKey = attachmentsKey(fallback?.type ?? '', fallback?.id ?? '');
  const { data: inheritedData = [] } = useQuery({
    queryKey: inheritedKey,
    queryFn: () => api<Attachment[]>(`core/attachments?${query(fallback!.type, fallback!.id)}`),
    enabled: Boolean(fallback) && !photo,
  });
  const inherited = photo ? undefined : inheritedData.find((a) => a.contentType.startsWith('image/'));
  const [dialog, setDialog] = useState<'search' | 'url' | null>(null);
  const [removing, setRemoving] = useState(false);
  const files = useRef<HTMLInputElement>(null);
  const camera = useRef<HTMLInputElement>(null);
  const add = useAction((file: File) => upload<Attachment>(`core/attachments?${query(type, id)}`, file), { success: t('photo.added'), invalidate: [key, photosKey(type)] });
  const remove = useAction((attachment: string) => send('DELETE', `core/attachments/${attachment}`), { success: t('photo.removed'), invalidate: [key, photosKey(type)] });
  const auto = useAction(() => send<{ attachment: Attachment; source: AttachmentSource }>('POST', `core/attachments/image-search/auto?${query(type, id)}`, { q: searchQuery }), {
    success: t('photo.added'),
    invalidate: [key, photosKey(type)],
  });
  const busy = add.isPending || remove.isPending || auto.isPending;
  const canSearch = capabilities.imageSearch && Boolean(searchQuery && searchQuery.trim().length >= 2);
  const onFile = (file: File | undefined) => {
    if (file) add.mutate(file);
  };
  return (
    <Stack align="center" gap="xs">
      {photo ? (
        <Image src={apiUrl(`core/attachments/${photo.id}/file`)} alt={label ?? ''} w={size} h={size} fit="contain" radius="sm" />
      ) : inherited ? (
        <>
          <Image src={apiUrl(`core/attachments/${inherited.id}/file`)} alt={label ?? ''} w={size} h={size} fit="contain" radius="sm" />
          <Text size="xs" c="dimmed">{t('photo.inherited')}</Text>
        </>
      ) : (
        <Text size="sm" c="dimmed">{t('photo.none')}</Text>
      )}
      {photo?.source && <PhotoAttribution source={photo.source} />}
      {editable && (
        <>
          <Group gap="xs" justify="center">
            <Button size="xs" variant="default" leftSection={<IconUpload size={14} />} loading={add.isPending} disabled={busy} onClick={() => pick(files.current)}>
              {photo ? t('photo.replace') : t('photo.add')}
            </Button>
            {canSearch && (
              <Button size="xs" variant="default" leftSection={<IconSparkles size={14} />} loading={auto.isPending} disabled={busy} onClick={() => auto.mutate(undefined)}>
                {t('photo.auto')}
              </Button>
            )}
            <Menu position="bottom-end" withinPortal>
              <Menu.Target>
                <Button size="xs" variant="subtle" px={6} disabled={busy} aria-label={t('photo.more')}><IconDots size={16} /></Button>
              </Menu.Target>
              <Menu.Dropdown>
                <Menu.Item leftSection={<IconCamera size={14} />} onClick={() => pick(camera.current)}>{t('photo.camera')}</Menu.Item>
                <Menu.Item leftSection={<IconLink size={14} />} onClick={() => setDialog('url')}>{t('photo.fromUrl')}</Menu.Item>
                {capabilities.imageSearch && <Menu.Item leftSection={<IconSearch size={14} />} onClick={() => setDialog('search')}>{t('photo.search')}</Menu.Item>}
                {photo && <Menu.Item color="red" leftSection={<IconTrash size={14} />} onClick={() => setRemoving(true)}>{t('photo.remove')}</Menu.Item>}
              </Menu.Dropdown>
            </Menu>
          </Group>
          <input ref={files} type="file" accept={ACCEPT} hidden onChange={(e) => onFile(e.currentTarget.files?.[0])} />
          <input ref={camera} type="file" accept="image/*" capture="environment" hidden onChange={(e) => onFile(e.currentTarget.files?.[0])} />
          {auto.error && <Text size="xs" c="red" ta="center">{t('photo.autoFailed')}</Text>}
        </>
      )}
      {photo && (
        <ConfirmDialog
          opened={removing}
          onClose={() => setRemoving(false)}
          title={t('photo.removeTitle')}
          description={t('photo.removeConfirm')}
          confirmLabel={t('photo.remove')}
          onConfirm={() => {
            remove.mutate(photo.id);
            setRemoving(false);
          }}
        />
      )}
      {dialog === 'search' && <SearchDialog type={type} id={id} q={searchQuery ?? ''} onClose={() => setDialog(null)} />}
      {dialog === 'url' && <UrlDialog type={type} id={id} onClose={() => setDialog(null)} />}
    </Stack>
  );
}

/** Composes a search text from the record's own words; empty parts are skipped, duplicates removed, at most 200 characters. */
export function imageSearchText(...parts: (string | null | undefined)[]): string {
  const words: string[] = [];
  for (const part of parts) for (const word of (part ?? '').split(/\s+/)) if (word && !words.some((w) => w.toLowerCase() === word.toLowerCase())) words.push(word);
  return words.join(' ').slice(0, 200);
}
