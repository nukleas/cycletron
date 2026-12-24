/**
 * Where to find more samples.
 *
 * TypeScript, not Rust, on purpose: this must stay out of the agent's sound
 * catalog, since the model cannot download anything or accept a site's terms
 * for the user.
 *
 * `license` states the publisher's own terms, never our reading of them.
 * Cycletron links to these sites; it does not host or license the audio.
 */

export interface SampleSource {
    name: string;
    url: string;
    license: string;
}

export const FREE_SAMPLE_SOURCES: readonly SampleSource[] = [
    {
        name: 'Legowelt',
        url: 'https://legowelt.org/samples/',
        license:
            'Stated terms: “The samples are free to download and use in your productions.” ' +
            'No redistribution grant.',
    },
    {
        name: 'Freesound',
        url: 'https://freesound.org/',
        license: 'Per sound: CC0, CC-BY, CC-BY-NC or Sampling+. Attribution is often required.',
    },
    {
        name: 'Internet Archive',
        url: 'https://archive.org/details/audio',
        license: 'Per item: public domain, Creative Commons, or all rights reserved.',
    },
    {
        name: 'SampleRadar',
        url: 'https://www.musicradar.com/news/tech/free-music-samples-royalty-free-loops-hits-and-multis-635408',
        license: 'MusicRadar states the samples are free to use, including in commercial productions.',
    },
    {
        name: '99Sounds',
        url: 'https://99sounds.org/',
        license: 'Stated as royalty-free for music production; the sample files may not be redistributed.',
    },
];
