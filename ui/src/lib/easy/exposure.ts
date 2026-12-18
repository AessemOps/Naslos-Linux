// Plain-language app exposure (D9) mapped onto the current exposure flags.
//
// The API today only knows `localOnly` (LAN allowlist) versus a public route.
// The three D9 levels are:
//   Local   ("Only at home")             -> localOnly: true
//   Private ("Home + my devices")        -> exposure.level: private (package N4)
//   Public  ("Anyone on the Internet")   -> localOnly: false
//
// Private stays disabled until the API reports support for it. N4 adds
// `exposure.level` to the catalog/apps exposure shape; when it lands the
// capability check below turns the choice on and `applyExposureLevel` already
// sends `level: 'private'`. Authelia rules are unchanged at every level.

export type ExposureLevel = 'local' | 'private' | 'public';

export interface ExposureChoice {
  id: ExposureLevel;
  label: string;
  description: string;
}

export const EXPOSURE_CHOICES: readonly ExposureChoice[] = [
  {
    id: 'local',
    label: 'Only at home',
    description: 'Only devices on your home network can open this app.'
  },
  {
    id: 'private',
    label: 'Home + my devices',
    description: 'Your home network and your own devices away from home can open this app.'
  },
  {
    id: 'public',
    label: 'Anyone on the Internet',
    description: 'Anyone on the Internet can reach this app.'
  }
];

/**
 * The D9 choices with the Public description conditional on whether the catalog
 * entry enables Authelia auth. A catalog app with `auth: false` must not be
 * described as still requiring Authelia sign-in.
 */
export function exposureChoices(auth = true): ExposureChoice[] {
  return EXPOSURE_CHOICES.map((choice) => {
    if (choice.id !== 'public') return choice;
    return {
      ...choice,
      description: auth
        ? 'Anyone on the Internet can reach this app; Authelia sign-in rules still apply.'
        : 'Anyone on the Internet can reach this app. Authelia sign-in is off for this catalog app.'
    };
  });
}

export const PRIVATE_EXPOSURE_HINT = 'Needs Remote access';

export interface ExposureFlags {
  subdomain: string;
  tls: boolean;
  auth: boolean;
  localOnly: boolean;
  internet: boolean;
  service?: string;
  port?: number;
  scheme?: string;
  level?: ExposureLevel;
}

export interface InstallExposure extends Omit<ExposureFlags, 'level'> {
  level?: ExposureLevel;
}

/**
 * Whether the API reports support for the D9 Private level.
 *
 * N4 adds `exposure.level` to the exposure object returned by the catalog and
 * apps APIs. An explicit `levels` capability list also counts. Until either is
 * present the Easy install form keeps "Home + my devices" disabled with the
 * "Needs Remote access" hint.
 */
export function privateExposureSupported(apiExposure: unknown): boolean {
  if (!apiExposure || typeof apiExposure !== 'object') return false;
  const exposure = apiExposure as Record<string, unknown>;
  if (Array.isArray(exposure.levels)) {
    return exposure.levels.includes('private');
  }
  return (
    exposure.level === 'local' ||
    exposure.level === 'private' ||
    exposure.level === 'public'
  );
}

/**
 * Default Easy-mode level. D9 makes Private the default for new apps once
 * Remote access is connected; until then a new app stays on the home network.
 */
export function defaultExposureLevel(remoteAccessConnected = false): ExposureLevel {
  return remoteAccessConnected ? 'private' : 'local';
}

/** The plain-language level the current flags represent. */
export function exposureLevelFromFlags(flags: {
  localOnly?: boolean;
  level?: unknown;
}): ExposureLevel {
  if (flags.level === 'local' || flags.level === 'private' || flags.level === 'public') {
    return flags.level;
  }
  return flags.localOnly ? 'local' : 'public';
}

/**
 * Apply one D9 level to the exposure payload for `POST/PUT /api/apps`.
 * Local/Public only touch the existing `localOnly` flag and omit `level` so
 * the current API contract is unchanged; Private (enabled once N4 reports
 * support) sends `level: 'private'`.
 */
export function applyExposureLevel(level: ExposureLevel, base: InstallExposure): InstallExposure {
  if (level === 'private') {
    return { ...base, localOnly: false, level: 'private' };
  }
  const { level: _unused, ...rest } = base;
  return { ...rest, localOnly: level === 'local' };
}
