import { Button, Group, Loader, SimpleGrid, Stack, Text, TextInput } from '@mantine/core';
import { useQuery } from '@tanstack/react-query';
import { useState } from 'react';
import { payoutAccountKind, type Person, type SelfContactInput } from '@forga/masterdata-contracts';
import { ibanError } from '../persons/MasterDataTab';
import { api, formatDate, send, useTranslation } from '@forga/web-sdk';
import { Panel, useAction } from '@forga/web-ui';
import { today as todayDate, useCatalogNames, useDepartments, useDisabledFields } from '../api';
import { MyDriverLicense } from '../driver-licenses/MyDriverLicense';

const KEY = ['masterdata', 'me'] as const;

function ContactForm({ person }: { person: Person }) {
  const { t } = useTranslation('masterdata');
  const { t: common } = useTranslation('common');
  const [form, setForm] = useState<SelfContactInput>({
    version: person.version,
    street: person.street,
    postalCode: person.postalCode,
    city: person.city,
    phonePrivate: person.phonePrivate,
    phoneMobile: person.phoneMobile,
    phoneWork: person.phoneWork,
    email: person.email,
    bank: person.bank ?? { iban: '', accountHolder: '' },
  });
  // A business partner account is kept by the administration: the bank fields are read-only.
  const partnerManaged = payoutAccountKind(person.bank) === 'business-partner';
  // Fields switched off in the settings (L10) are neither shown nor stored.
  const off = useDisabledFields();
  const field = (key: 'street' | 'postalCode' | 'city' | 'phonePrivate' | 'phoneMobile' | 'phoneWork' | 'email', label: string) =>
    off.has(key as never) ? null : <TextInput label={label} value={form[key] ?? ''} onChange={(e) => setForm({ ...form, [key]: e.currentTarget.value })} />;
  const save = useAction(() => send<Person>('PUT', 'masterdata/me', form), { success: t('me.saved'), invalidate: [KEY], onSuccess: (p) => setForm((f) => ({ ...f, version: p.version })) });
  return (
    <Stack gap="sm">
      <SimpleGrid cols={{ base: 1, sm: 3 }}>
        {field('street', t('person.street'))}
        {field('postalCode', t('person.postalCode'))}
        {field('city', t('person.city'))}
        {field('phonePrivate', t('person.phonePrivate'))}
        {field('phoneMobile', t('person.phoneMobile'))}
        {field('phoneWork', t('person.phoneWork'))}
        {field('email', t('person.email'))}
        {!off.has('bank') && (
          <>
            {partnerManaged && <Text size="xs" c="dimmed">{t('me.partnerManaged')}</Text>}
            <TextInput label={t('person.iban')} disabled={partnerManaged} value={form.bank?.iban ?? ''} onChange={(e) => setForm({ ...form, bank: { iban: e.currentTarget.value, accountHolder: form.bank?.accountHolder ?? '' } })} error={ibanError(form.bank?.iban, t('person.invalidIban'))} />
            <TextInput label={t('person.accountHolder')} disabled={partnerManaged} value={form.bank?.accountHolder ?? ''} onChange={(e) => setForm({ ...form, bank: { iban: form.bank?.iban ?? '', accountHolder: e.currentTarget.value } })} />
          </>
        )}
      </SimpleGrid>
      <Group justify="space-between">
        <Text size="xs" c="dimmed">{t('me.contactHint')}</Text>
        <Button loading={save.isPending} disabled={Boolean(ibanError(form.bank?.iban, 'invalid'))} onClick={() => save.mutate(undefined)}>{common('actions.save')}</Button>
      </Group>
    </Stack>
  );
}

/** "My area": the own file (read), the own driving licence and contact details (editable). */
export function MyData() {
  const { t, i18n } = useTranslation('masterdata');
  const { data: person, isPending } = useQuery({ queryKey: KEY, queryFn: () => api<Person>('masterdata/me') });
  const { data: departments = [] } = useDepartments();
  const rank = useCatalogNames('rank');
  const qualification = useCatalogNames('qualification');
  const honor = useCatalogNames('honor');
  const [today] = useState(todayDate);
  if (!person) return isPending ? <Loader m="xl" /> : null;
  const memberships = person.memberships.filter((m) => !m.to || m.to >= today);
  const lines: [string, string][] = [
    [t('me.departments'), memberships.map((m) => departments.find((d) => d.id === m.departmentId)?.name ?? '').filter(Boolean).join(', ')],
    [t('me.rank'), person.rank ? `${rank(person.rank, i18n.language)} (${formatDate(person.ranks.at(-1)?.since, i18n.language)})` : '–'],
    [t('me.joined'), formatDate(person.joinedOn, i18n.language)],
    [t('me.qualifications'), person.qualifications.map((q) => qualification(q.qualification, i18n.language)).join(', ') || '–'],
    [t('me.honors'), person.honors.map((h) => `${honor(h.honor, i18n.language)} (${formatDate(h.awardedOn, i18n.language)})`).join(', ') || '–'],
  ];
  return (
    <Stack gap="md">
      <Panel title={t('me.file', { name: `${person.firstName} ${person.lastName}` })}>
        <Stack gap={4}>
          {lines.map(([label, value]) => (
            <Group key={label} gap="xs" wrap="nowrap" align="flex-start">
              <Text size="sm" c="dimmed" w={160}>{label}</Text>
              <Text size="sm">{value}</Text>
            </Group>
          ))}
        </Stack>
      </Panel>
      <MyDriverLicense />
      <Panel title={t('me.contact')}>
        <ContactForm key={person.id} person={person} />
      </Panel>
    </Stack>
  );
}
