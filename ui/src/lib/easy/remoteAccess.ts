// Remote access (NetBird) state for the Easy Home card.
//
// NetBird enrolment and status arrive in packages N2/N5. Until then a node has
// no remote access configuration, so the card reports "Not set up". This small
// seam lets N5 replace the source with the real remote-access status read
// without changing the card's loading/error/empty states.

export type RemoteAccessState = 'not-set-up' | 'connected' | 'disconnected';

export interface RemoteAccessStatus {
  state: RemoteAccessState;
  /** The NetBird address or dashboard host once N2/N5 expose it. */
  address?: string;
}

export async function loadRemoteAccessStatus(): Promise<RemoteAccessStatus> {
  return { state: 'not-set-up' };
}
