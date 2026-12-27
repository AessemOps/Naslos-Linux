// Node display-timezone helpers (FR-EASY-11).
//
// The node's server settings store a display name and an IANA timezone. Talos
// and every schedule remain in UTC; this module only formats stored timestamps
// for display and computes the UTC run-at time for a new schedule's local
// default.

const FALLBACK_TIMEZONE = 'UTC';

function validTimezone(timezone: string): string {
  const trimmed = (timezone ?? '').trim();
  if (!trimmed) return FALLBACK_TIMEZONE;
  try {
    new Intl.DateTimeFormat('en-US', { timeZone: trimmed }).format(new Date());
    return trimmed;
  } catch {
    return FALLBACK_TIMEZONE;
  }
}

export function normalizeComparableTimezone(timezone: string): string {
  return validTimezone(timezone);
}

/**
 * Matches the API's `is_valid_timezone` shape rule: non-empty, at most 64
 * chars, `Area/City` segments of ASCII letters/digits/`_+-`, and no leading
 * sign on the first segment (so `-UTC`/`+UTC` are rejected like the API).
 */
export function hasValidTimezoneShape(value: string): boolean {
  const timezone = (value ?? '').trim();
  if (!timezone || timezone.length > 64) return false;
  const segments = timezone.split('/');
  if (
    !segments.every(
      (segment) =>
        segment.length > 0 &&
        segment !== '.' &&
        segment !== '..' &&
        /^[A-Za-z0-9_+-]+$/.test(segment)
    )
  ) {
    return false;
  }
  return !/^[+-]/.test(segments[0]);
}

/** Client-side validation: API shape plus an IANA zone known to Intl. */
export function isValidIanaTimezone(value: string): boolean {
  const timezone = (value ?? '').trim();
  if (!hasValidTimezoneShape(timezone)) return false;
  try {
    new Intl.DateTimeFormat('en-US', { timeZone: timezone }).format(new Date());
    return true;
  } catch {
    return false;
  }
}

/** Format an instant in the node's display timezone (falls back to UTC). */
export function formatInTimezone(
  value: string | number | Date,
  timezone: string,
  options: Intl.DateTimeFormatOptions = {
    dateStyle: 'medium',
    timeStyle: 'short'
  }
): string {
  const date = value instanceof Date ? value : new Date(value);
  if (Number.isNaN(date.getTime())) return '';
  try {
    return new Intl.DateTimeFormat('en-US', {
      ...options,
      timeZone: validTimezone(timezone)
    }).format(date);
  } catch {
    return date.toISOString();
  }
}

interface ZonedParts {
  year: number;
  month: number;
  day: number;
  hour: number;
  minute: number;
  second: number;
}

function zonedParts(date: Date, timezone: string): ZonedParts | null {
  try {
    const formatter = new Intl.DateTimeFormat('en-US', {
      timeZone: validTimezone(timezone),
      hourCycle: 'h23',
      year: 'numeric',
      month: '2-digit',
      day: '2-digit',
      hour: '2-digit',
      minute: '2-digit',
      second: '2-digit'
    });
    const parts = formatter.formatToParts(date);
    const get = (type: Intl.DateTimeFormatPartTypes) =>
      Number(parts.find((part) => part.type === type)?.value ?? NaN);
    const parsed = {
      year: get('year'),
      month: get('month'),
      day: get('day'),
      hour: get('hour'),
      minute: get('minute'),
      second: get('second')
    };
    return Object.values(parsed).some((n) => !Number.isFinite(n)) ? null : parsed;
  } catch {
    return null;
  }
}

/** Minutes the timezone is ahead of UTC at `date` (Europe/Berlin summer: 120). */
export function timezoneOffsetMinutes(date: Date, timezone: string): number {
  const parts = zonedParts(date, timezone);
  if (!parts) return 0;
  const asUtc = Date.UTC(
    parts.year,
    parts.month - 1,
    parts.day,
    parts.hour,
    parts.minute,
    parts.second
  );
  return Math.round((asUtc - date.getTime()) / 60000);
}

function pad2(value: number): string {
  return String(value).padStart(2, '0');
}

interface WallClock {
  year: number;
  month: number;
  day: number;
  hour: number;
  minute: number;
}

function wallClockToUtcDate(local: WallClock, timezone: string): Date {
  const targetAsUtc = Date.UTC(
    local.year,
    local.month - 1,
    local.day,
    local.hour,
    local.minute,
    0,
    0
  );
  let candidate = targetAsUtc;
  const seen = new Set<number>();
  // Resolve the offset for the candidate instant itself; two passes settle the
  // common DST boundary because the offset can change between the guess and
  // the actual UTC instant. For a nonexistent spring-forward wall time the
  // candidates oscillate; pick the later instant so the gap always shifts
  // forward consistently across zones.
  for (let pass = 0; pass < 4; pass += 1) {
    if (seen.has(candidate)) return new Date(candidate);
    seen.add(candidate);
    const offset = timezoneOffsetMinutes(new Date(candidate), timezone);
    const next = targetAsUtc - offset * 60000;
    if (next === candidate) return new Date(candidate);
    if (seen.has(next)) return new Date(Math.max(candidate, next));
    candidate = next;
  }
  return new Date(candidate);
}

function parseLocalTime(localTime: string): { hour: number; minute: number } | null {
  const match = /^(\d{1,2}):(\d{2})$/.exec((localTime ?? '').trim());
  if (!match) return null;
  const hour = Number(match[1]);
  const minute = Number(match[2]);
  if (hour > 23 || minute > 59) return null;
  return { hour, minute };
}

/**
 * Convert a wall-clock `HH:MM` on the reference's local calendar date in the
 * node timezone to the `HH:MM` UTC value a new schedule stores. An
 * unparseable input defaults to `02:00`.
 */
export function zonedTimeToUtcRunAt(
  localTime: string,
  timezone: string,
  reference: Date = new Date()
): string {
  const time = parseLocalTime(localTime);
  const local = zonedParts(reference, timezone);
  if (!time || !local) return '02:00';
  const out = wallClockToUtcDate(
    {
      year: local.year,
      month: local.month,
      day: local.day,
      hour: time.hour,
      minute: time.minute
    },
    timezone
  );
  return `${pad2(out.getUTCHours())}:${pad2(out.getUTCMinutes())}`;
}

const WEEKDAYS = ['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat'] as const;

/**
 * Convert a weekly local default (`Sun` + `HH:MM`) to the UTC weekday and
 * time the API stores. Both the day-of-week and clock time move with the
 * timezone offset (Asia/Tokyo Sunday 02:30 is Saturday 17:30 UTC).
 */
export function zonedWeeklyRunAt(
  localWeekday: string,
  localTime: string,
  timezone: string,
  reference: Date = new Date()
): string {
  const dayIndex = WEEKDAYS.findIndex(
    (day) => day.toLowerCase() === (localWeekday ?? '').trim().slice(0, 3).toLowerCase()
  );
  const time = parseLocalTime(localTime);
  const local = zonedParts(reference, timezone);
  if (dayIndex < 0 || !time || !local) return `Sun ${pad2(time?.hour ?? 2)}:${pad2(time?.minute ?? 30)}`;
  const referenceDay = new Date(Date.UTC(local.year, local.month - 1, local.day));
  const delta = (dayIndex - referenceDay.getUTCDay() + 7) % 7;
  const targetDay = new Date(
    Date.UTC(local.year, local.month - 1, local.day + delta)
  );
  const out = wallClockToUtcDate(
    {
      year: targetDay.getUTCFullYear(),
      month: targetDay.getUTCMonth() + 1,
      day: targetDay.getUTCDate(),
      hour: time.hour,
      minute: time.minute
    },
    timezone
  );
  return `${WEEKDAYS[out.getUTCDay()]} ${pad2(out.getUTCHours())}:${pad2(out.getUTCMinutes())}`;
}

/** The UTC `HH:MM` for a new schedule whose local default is `02:00`. */
export function defaultNewScheduleRunAt(
  timezone: string,
  localTime = '02:00',
  reference: Date = new Date()
): string {
  return zonedTimeToUtcRunAt(localTime, timezone, reference);
}

/** Show a stored UTC `HH:MM` in the node's timezone, e.g. "04:00". */
export function formatUtcRunAtInTimezone(
  utcTime: string,
  timezone: string,
  reference: Date = new Date()
): string {
  const match = /^(\d{1,2}):(\d{2})$/.exec((utcTime ?? '').trim());
  if (!match) return utcTime;
  const date = new Date(
    Date.UTC(
      reference.getUTCFullYear(),
      reference.getUTCMonth(),
      reference.getUTCDate(),
      Number(match[1]),
      Number(match[2])
    )
  );
  const parts = zonedParts(date, timezone);
  if (!parts) return utcTime;
  return `${pad2(parts.hour)}:${pad2(parts.minute)}`;
}
