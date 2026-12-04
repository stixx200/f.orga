import { imageFileName, licenseRank, parseCommons, parseOpenverse, plainText, rankCandidates, type RawImage } from './image-search.js';
import { sniffImageType } from './attachments.js';

const image = (over: Partial<RawImage>): RawImage => ({
  providerId: 'test',
  title: 'Helm',
  creator: 'A. Author',
  license: 'CC BY 4.0',
  licenseUrl: 'https://creativecommons.org/licenses/by/4.0/',
  sourceUrl: 'https://example.org/helm',
  imageUrl: 'https://example.org/helm.jpg',
  thumbnailUrl: 'https://example.org/helm-t.jpg',
  width: 1200,
  height: 800,
  ...over,
});

describe('parseOpenverse', () => {
  it('maps results and builds the licence name', () => {
    const [first, second] = parseOpenverse({
      results: [
        { url: 'https://x.org/a.jpg', title: 'A', creator: 'Bob', license: 'by-sa', license_version: '4.0', license_url: 'https://cc/by-sa', foreign_landing_url: 'https://x.org/a', thumbnail: 'https://api/t/a', width: 800, height: 600 },
        { url: 'https://x.org/b.png', license: 'cc0', license_version: '1.0' },
        { title: 'without url' },
      ],
    });
    expect(first).toMatchObject({ providerId: 'openverse', license: 'CC BY-SA 4.0', creator: 'Bob', sourceUrl: 'https://x.org/a', thumbnailUrl: 'https://api/t/a', width: 800 });
    expect(second).toMatchObject({ license: 'CC0 1.0', creator: null, title: null });
    expect(parseOpenverse({}).length + parseOpenverse(null).length).toBe(0);
  });
});

describe('parseCommons', () => {
  it('maps pages in search order, strips HTML and skips non-bitmaps', () => {
    const images = parseCommons({
      query: {
        pages: {
          '2': { index: 2, title: 'File:Second.png', imageinfo: [{ url: 'https://u/2.png', mime: 'image/png', width: 900, height: 900, descriptionurl: 'https://c/2', extmetadata: {} }] },
          '1': {
            index: 1,
            title: 'File:First.jpg',
            imageinfo: [
              {
                url: 'https://u/1.jpg',
                thumburl: 'https://u/t/1.jpg',
                mime: 'image/jpeg',
                width: 3000,
                height: 2000,
                descriptionurl: 'https://c/1',
                extmetadata: { Artist: { value: '<a href="x">Jane &amp; Joe</a>' }, LicenseShortName: { value: 'CC BY-SA 4.0' }, LicenseUrl: { value: 'https://cc/by-sa' } },
              },
            ],
          },
          '3': { index: 3, title: 'File:Drawing.svg', imageinfo: [{ url: 'https://u/3.svg', mime: 'image/svg+xml' }] },
        },
      },
    });
    expect(images.map((i) => i.imageUrl)).toEqual(['https://u/1.jpg', 'https://u/2.png']);
    expect(images[0]).toMatchObject({ providerId: 'wikimedia', creator: 'Jane & Joe', license: 'CC BY-SA 4.0', title: 'First.jpg', thumbnailUrl: 'https://u/t/1.jpg' });
    expect(parseCommons({})).toEqual([]);
  });

  it('plainText removes markup', () => expect(plainText('<b>a</b>  &lt;b&gt;')).toBe('a <b>'));
});

describe('licenseRank', () => {
  it.each([
    ['CC0 1.0', 3],
    ['PDM 1.0', 3],
    ['Public domain', 3],
    ['CC BY 4.0', 2],
    ['CC BY-SA 3.0', 2],
    ['CC BY-NC 4.0', 0],
    ['CC BY-ND 2.0', 0],
    ['All rights reserved', 0],
    [null, 0],
  ])('%s -> %s', (license, rank) => expect(licenseRank(license)).toBe(rank));
});

describe('rankCandidates', () => {
  it('drops unsuitable candidates', () => {
    const ranked = rankCandidates([
      image({ imageUrl: 'https://x/a.svg' }),
      image({ imageUrl: 'https://x/a.gif' }),
      image({ imageUrl: 'https://x/small.jpg', width: 200, height: 150 }),
      image({ imageUrl: 'https://x/nc.jpg', license: 'CC BY-NC 4.0' }),
      image({ imageUrl: 'https://x/ok.jpg' }),
    ]);
    expect(ranked.map((i) => i.imageUrl)).toEqual(['https://x/ok.jpg']);
  });

  it('prefers public domain and landscape, keeps provider order between equals', () => {
    const ranked = rankCandidates([
      image({ imageUrl: 'https://x/portrait.jpg', width: 800, height: 1600 }),
      image({ imageUrl: 'https://x/by1.jpg' }),
      image({ imageUrl: 'https://x/cc0.jpg', license: 'CC0 1.0' }),
      image({ imageUrl: 'https://x/by2.jpg' }),
    ]);
    expect(ranked.map((i) => i.imageUrl)).toEqual(['https://x/cc0.jpg', 'https://x/by1.jpg', 'https://x/by2.jpg', 'https://x/portrait.jpg']);
  });
});

describe('image validation helpers', () => {
  it('detects the type by magic bytes', () => {
    expect(sniffImageType(Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0]))).toBe('image/png');
    expect(sniffImageType(Buffer.from([0xff, 0xd8, 0xff, 0xe0]))).toBe('image/jpeg');
    expect(sniffImageType(Buffer.from('RIFF\0\0\0\0WEBPVP8 '))).toBe('image/webp');
    expect(sniffImageType(Buffer.from('<svg xmlns="http://www.w3.org/2000/svg"/>'))).toBeNull();
    expect(sniffImageType(Buffer.from('GIF89a'))).toBeNull();
  });

  it('builds a safe file name', () => {
    expect(imageFileName(new URL('https://x.org/a/Helm%20Typ%201.jpeg?x=1'), 'image/jpeg')).toBe('Helm_Typ_1.jpeg');
    expect(imageFileName(new URL('https://x.org/photo.php'), 'image/png')).toBe('photo.png');
    expect(imageFileName(new URL('https://x.org/'), 'image/webp')).toBe('image.webp');
  });
});
