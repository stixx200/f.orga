import { ActionIcon, Button, Modal, Stack, Text, TextInput, type TextInputProps, Tooltip } from '@mantine/core';
import { IconCamera, IconNfc } from '@tabler/icons-react';
import { useEffect, useRef, useState } from 'react';
import { useTranslation } from '@forga/web-sdk';
import { Notice } from './Notice';

/**
 * Barcode detection of the browser (Chrome, Edge, Android). Browsers without it (Safari on iOS, Firefox) use the
 * JavaScript decoder of ZXing, loaded only when the camera is opened.
 */
interface Detector {
  detect(source: HTMLVideoElement): Promise<{ rawValue: string }[]>;
}
type DetectorClass = new (options: { formats: string[] }) => Detector;
const barcodeDetector = () => (window as unknown as { BarcodeDetector?: DetectorClass }).BarcodeDetector;

/** Labels of f.orga (QR) and the usual barcodes on equipment and clothing. */
export const CODE_FORMATS = ['qr_code', 'code_128', 'code_39', 'code_93', 'ean_13', 'ean_8', 'upc_a', 'data_matrix', 'itf'];

/** Live camera stream: needs a secure context (HTTPS or localhost); missing on plain HTTP in the LAN. */
export function liveCameraSupported(): boolean {
  return typeof navigator !== 'undefined' && Boolean(navigator.mediaDevices?.getUserMedia);
}

/** Camera UI is offered whenever we can open a live stream or take a photo to decode. */
export function cameraScanSupported(): boolean {
  return typeof window !== 'undefined';
}

/** Decodes the video with the ZXing fallback; returns a function that stops it. */
async function zxingDecode(video: HTMLVideoElement, onValue: (value: string) => void): Promise<() => void> {
  const { BarcodeFormat, BrowserMultiFormatReader } = await import('@zxing/browser');
  const { DecodeHintType } = await import('@zxing/library');
  const formats = [BarcodeFormat.QR_CODE, BarcodeFormat.CODE_128, BarcodeFormat.CODE_39, BarcodeFormat.CODE_93, BarcodeFormat.EAN_13, BarcodeFormat.EAN_8, BarcodeFormat.UPC_A, BarcodeFormat.DATA_MATRIX, BarcodeFormat.ITF];
  const reader = new BrowserMultiFormatReader(new Map([[DecodeHintType.POSSIBLE_FORMATS, formats]]), { delayBetweenScanAttempts: 300 });
  const controls = await reader.decodeFromVideoElement(video, (result) => {
    if (result) onValue(result.getText());
  });
  return () => controls.stop();
}

async function zxingFromImage(file: File): Promise<string | null> {
  const { BrowserMultiFormatReader } = await import('@zxing/browser');
  const url = URL.createObjectURL(file);
  try {
    const result = await new BrowserMultiFormatReader().decodeFromImageUrl(url);
    return result.getText();
  } catch {
    return null;
  } finally {
    URL.revokeObjectURL(url);
  }
}

let audioContext: AudioContext | undefined;
/** One shared audio context: a new one per beep stays silent in browsers that start audio only after a gesture. */
function audio(): AudioContext | undefined {
  if (audioContext) return audioContext;
  const Context = window.AudioContext ?? (window as unknown as { webkitAudioContext?: typeof AudioContext }).webkitAudioContext;
  if (!Context) return undefined;
  audioContext = new Context();
  return audioContext;
}

// The first tap, click or key press wakes the audio context, so a beep after an asynchronous lookup (a code that was
// not found) is audible, also on iOS.
if (typeof window !== 'undefined') {
  for (const type of ['pointerdown', 'keydown', 'touchend']) {
    window.addEventListener(type, () => void audio()?.resume().catch(() => undefined), { passive: true });
  }
}

function tone(context: AudioContext, frequency: number, at: number, duration: number, wave: OscillatorType, level: number): void {
  const oscillator = context.createOscillator();
  const volume = context.createGain();
  oscillator.type = wave;
  oscillator.frequency.value = frequency;
  volume.gain.setValueAtTime(level, at);
  volume.gain.exponentialRampToValueAtTime(0.0001, at + duration);
  oscillator.connect(volume).connect(context.destination);
  oscillator.start(at);
  oscillator.stop(at + duration + 0.02);
}

/**
 * Feedback when a code was read: a short vibration (where supported) and a beep. A code that was not found sounds
 * different and clearly: two falling low tones, long enough to notice in a noisy engine house.
 */
export function signalScan(ok = true): void {
  try {
    navigator.vibrate?.(ok ? 80 : [200, 100, 200]);
  } catch {
    // Vibration is optional.
  }
  try {
    const context = audio();
    if (!context) return;
    void context.resume().catch(() => undefined);
    const now = context.currentTime;
    if (ok) {
      tone(context, 1200, now, 0.1, 'sine', 0.2);
    } else {
      tone(context, 330, now, 0.22, 'square', 0.25);
      tone(context, 220, now + 0.26, 0.3, 'square', 0.25);
    }
  } catch {
    // Sound is optional.
  }
}

/** Web NFC (Chrome on Android) reads the ID of RFID/NFC chips at 13.56 MHz. */
interface NfcReader {
  scan(options: { signal: AbortSignal }): Promise<void>;
  addEventListener(type: 'reading', listener: (event: { serialNumber: string }) => void, options: { signal: AbortSignal }): void;
}
const nfcReader = () => (window as unknown as { NDEFReader?: new () => NfcReader }).NDEFReader;

export function nfcSupported(): boolean {
  return Boolean(nfcReader());
}

/** Waits for the next chip held to the phone and returns its ID; ends when `signal` aborts. */
export async function readNfc(signal: AbortSignal): Promise<string> {
  const Reader = nfcReader();
  if (!Reader) throw new Error('nfc unsupported');
  const reader = new Reader();
  await reader.scan({ signal });
  return new Promise((resolve) => reader.addEventListener('reading', (event) => resolve(event.serialNumber), { signal }));
}

/** Photo capture + ZXing decode: works without HTTPS (unlike getUserMedia). */
function CaptureDecode({ onCode }: { onCode: (code: string) => void }) {
  const { t } = useTranslation('common');
  const input = useRef<HTMLInputElement>(null);
  const [busy, setBusy] = useState(false);
  const [failed, setFailed] = useState(false);

  const pick = async (file: File | undefined) => {
    if (!file) return;
    setBusy(true);
    setFailed(false);
    try {
      const value = await zxingFromImage(file);
      if (value) {
        signalScan(true);
        onCode(value);
      } else {
        signalScan(false);
        setFailed(true);
      }
    } finally {
      setBusy(false);
    }
  };

  return (
    <Stack gap="sm">
      {!liveCameraSupported() && <Text size="sm" c="dimmed">{t('codes.captureHint')}</Text>}
      <input
        ref={input}
        type="file"
        accept="image/*"
        capture="environment"
        hidden
        onChange={(e) => {
          const file = e.currentTarget.files?.[0];
          e.currentTarget.value = '';
          void pick(file);
        }}
      />
      <Button loading={busy} leftSection={<IconCamera size={18} />} onClick={() => input.current?.click()}>
        {t('codes.capture')}
      </Button>
      {failed && <Notice kind="warning">{t('codes.noCamera')}</Notice>}
    </Stack>
  );
}

/**
 * Camera image that reports each code seen. The same code stays in front of the camera for a while: it is reported
 * once until another one is seen. Without a live stream (HTTP in the LAN), a photo is decoded instead.
 */
export function CodeCamera({ onCode, height = 320 }: { onCode: (code: string) => void; height?: number }) {
  const { t } = useTranslation('common');
  const video = useRef<HTMLVideoElement>(null);
  const [state, setState] = useState<'starting' | 'on' | 'unavailable'>(() => (liveCameraSupported() ? 'starting' : 'unavailable'));
  const report = useRef(onCode);
  useEffect(() => {
    report.current = onCode;
  });

  useEffect(() => {
    if (!liveCameraSupported()) return;
    const Barcode = barcodeDetector();
    let stream: MediaStream | null = null;
    let timer: number | undefined;
    let stopFallback: (() => void) | null = null;
    let stopped = false;
    let previous = '';
    const seen = (value: string | undefined) => {
      if (value && value !== previous) {
        previous = value;
        report.current(value);
      }
    };
    navigator.mediaDevices
      .getUserMedia({ video: { facingMode: 'environment' } })
      .then(async (s) => {
        if (stopped) {
          for (const track of s.getTracks()) track.stop();
          return;
        }
        stream = s;
        if (video.current) {
          video.current.srcObject = s;
          void video.current.play();
        }
        setState('on');
        if (!Barcode) {
          // Without the detector of the browser: ZXing reads the same video.
          if (!video.current) return;
          const stop = await zxingDecode(video.current, seen);
          if (stopped) stop();
          else stopFallback = stop;
          return;
        }
        const detector = new Barcode({ formats: CODE_FORMATS });
        timer = window.setInterval(() => {
          if (!video.current || video.current.readyState < 2) return;
          detector
            .detect(video.current)
            .then((codes) => seen(codes[0]?.rawValue))
            .catch(() => undefined);
        }, 400);
      })
      .catch(() => setState('unavailable'));
    return () => {
      stopped = true;
      window.clearInterval(timer);
      stopFallback?.();
      for (const track of stream?.getTracks() ?? []) track.stop();
    };
  }, []);

  if (state === 'unavailable') return <CaptureDecode onCode={onCode} />;
  if (state === 'starting') return <Text size="sm" c="dimmed">{t('codes.camera')}…</Text>;
  return <video ref={video} muted playsInline style={{ width: '100%', maxHeight: height, background: '#000', borderRadius: 4 }} />;
}

/**
 * Field for a barcode or RFID chip. Hand scanners and RFID readers type into it like a keyboard; on phones the
 * camera (barcodes) or NFC (chips) fill it.
 */
export function CodeInput({ value, onChange, source, repeat = false, ...props }: Omit<TextInputProps, 'value' | 'onChange'> & { value: string; onChange: (value: string) => void; source: 'camera' | 'nfc'; repeat?: boolean }) {
  const { t } = useTranslation('common');
  const [camera, setCamera] = useState(false);
  const [reading, setReading] = useState<AbortController | null>(null);
  useEffect(() => () => reading?.abort(), [reading]);

  const read = () => {
    if (reading) {
      reading.abort();
      setReading(null);
      return;
    }
    const controller = new AbortController();
    setReading(controller);
    readNfc(controller.signal)
      .then((id) => {
        signalScan();
        onChange(id);
      })
      .catch(() => undefined)
      .finally(() => {
        controller.abort();
        setReading(null);
      });
  };

  const button =
    source === 'camera' && cameraScanSupported() ? (
      <Tooltip label={t('codes.camera')}>
        <ActionIcon variant="subtle" onClick={() => setCamera(true)} aria-label={t('codes.camera')}>
          <IconCamera size={18} />
        </ActionIcon>
      </Tooltip>
    ) : source === 'nfc' && nfcSupported() ? (
      <Tooltip label={reading ? t('codes.nfcWaiting') : t('codes.nfc')}>
        <ActionIcon variant={reading ? 'filled' : 'subtle'} onClick={read} aria-label={t('codes.nfc')}>
          <IconNfc size={18} />
        </ActionIcon>
      </Tooltip>
    ) : null;

  return (
    <>
      <TextInput {...props} value={value} onChange={(e) => onChange(e.currentTarget.value)} rightSection={button} />
      {camera && (
        <Modal opened onClose={() => setCamera(false)} title={t('codes.camera')} size="lg">
          <CodeCamera
            onCode={(code) => {
              signalScan();
              onChange(code);
              if (!repeat) setCamera(false);
            }}
          />
        </Modal>
      )}
    </>
  );
}
