import { msg } from '@lit/localize';
import { apiFetch, ApiError } from '@/shared/services/http-client';
import { notificationService } from '@/features/notifications';
import type { AuthState, GroupInfo, User } from '../types/auth.types';

// Backend response shapes (epoch SECONDS — converted to ms on receipt).

interface SessionUserResponse {
  id: string;
  username: string;
  displayName: string;
  email: string | null;
}

interface SessionResponse {
  user: SessionUserResponse;
  sessionExpiresAt: number | null;
  writeUntil: number | null;
}

/** Message posted back by the `/reauth-complete` page in the popup. */
interface ReauthCompleteMessage {
  type: 'kanidm-reauth';
  ok: boolean;
  error: string | null;
}

interface ProfileGroupResponse {
  uuid: string;
  name: string | null;
}

interface ProfileResponse {
  user: SessionUserResponse;
  groups: ProfileGroupResponse[];
}

/**
 * Step-up re-authentication is a Kanidm OIDC popup flow: the popup lands on
 * `/reauth-complete`, postMessages the outcome to this window and closes.
 */
const REAUTH_POPUP_NAME = 'kadmin-reauth';
const REAUTH_POPUP_FEATURES = 'popup=yes,width=520,height=640';
const REAUTH_COMPLETE_PATH = '/reauth-complete';
/** How often the opener checks whether the user closed the popup manually. */
const REAUTH_POLL_MS = 500;
/**
 * Give up on a popup that never reports back (matches the backend pending
 * flow TTL) so a write operation can never hang forever.
 */
const REAUTH_TIMEOUT_MS = 10 * 60 * 1000;

class AuthService {
  private static instance: AuthService;

  private authState: AuthState = {
    isAuthenticated: false,
    user: null,
    sessionExpiresAt: null,
    writeUntil: null,
    groups: [],
  };

  private initPromise: Promise<void> | null = null;
  private stepUpResolve: ((confirmed: boolean) => void) | null = null;

  private constructor() {
    // The shared http client signals session expiry from any API call.
    window.addEventListener('auth-session-expired', () => {
      void this.handleSessionExpired();
    });
  }

  static getInstance(): AuthService {
    if (!AuthService.instance) {
      AuthService.instance = new AuthService();
    }
    return AuthService.instance;
  }

  /**
   * Initialize auth state. Safe to call from multiple components; the
   * underlying session request runs once. A 401 here simply means "not
   * authenticated" (no cookie) and is not an error. A backend failure
   * (e.g. 502 kanidm_unreachable while Kanidm is down) also leaves the
   * app in the unauthenticated state instead of rejecting every caller;
   * the cached promise is cleared so a later init() can retry.
   */
  async init(): Promise<void> {
    if (!this.initPromise) {
      this.initPromise = this.restoreSession().catch(() => {
        this.resetState();
        this.initPromise = null;
      });
    }
    return this.initPromise;
  }

  /** Re-fetch the session state from the backend. */
  async refresh(): Promise<void> {
    await this.restoreSession();
  }

  private async restoreSession(): Promise<void> {
    try {
      const session = await apiFetch<SessionResponse>('/api/auth/session', {
        ignoreSessionExpired: true,
      });
      this.applySession(session);
    } catch (error) {
      if (error instanceof ApiError && error.status === 401) {
        this.resetState();
        return;
      }
      throw error;
    }
    await this.fetchProfile();
  }

  private async fetchProfile(): Promise<void> {
    try {
      const profile = await apiFetch<ProfileResponse>('/api/auth/profile', {
        ignoreSessionExpired: true,
      });
      this.authState = {
        ...this.authState,
        groups: profile.groups.map((group) => ({
          uuid: group.uuid,
          name: group.name,
        })),
      };
      this.notifyStateChanged();
    } catch (error) {
      if (error instanceof ApiError && error.status === 401) {
        this.resetState();
        this.notifyStateChanged();
      }
      // Other failures: keep the session, leave groups empty.
    }
  }

  /** Broadcast every auth state mutation to interested components (D7). */
  private notifyStateChanged(): void {
    window.dispatchEvent(new CustomEvent('auth-state-changed'));
  }

  private applySession(session: SessionResponse): void {
    this.authState = {
      isAuthenticated: true,
      user: {
        id: session.user.id,
        username: session.user.username,
        displayName: session.user.displayName,
        email: session.user.email ?? undefined,
      },
      sessionExpiresAt:
        session.sessionExpiresAt !== null
          ? session.sessionExpiresAt * 1000
          : null,
      writeUntil:
        session.writeUntil !== null ? session.writeUntil * 1000 : null,
      groups: this.authState.groups,
    };
    this.notifyStateChanged();
  }

  private resetState(): void {
    this.authState = {
      isAuthenticated: false,
      user: null,
      sessionExpiresAt: null,
      writeUntil: null,
      groups: [],
    };
    this.notifyStateChanged();
  }

  getAuthState(): AuthState {
    return { ...this.authState };
  }

  isAuthenticated(): boolean {
    return this.authState.isAuthenticated;
  }

  getUser(): User | null {
    return this.authState.user ? { ...this.authState.user } : null;
  }

  /**
   * Resolved group names (null names dropped, realm suffix stripped —
   * Kanidm returns spn-shaped names like 'idm_people_admins@localhost').
   */
  getGroups(): string[] {
    return this.authState.groups
      .map((group) => group.name)
      .filter((name): name is string => name !== null)
      .map((name) => name.split('@')[0]);
  }

  /** Raw profile groups (uuid + name|null). */
  getGroupInfo(): GroupInfo[] {
    return [...this.authState.groups];
  }

  hasGroup(name: string): boolean {
    return this.getGroups().includes(name);
  }

  /**
   * Sign-in/write-window entry point for the browser: `/api/auth/login`
   * starts the Kanidm OIDC Authorization Code + PKCE flow and redirects
   * back to `returnTo` once a session exists. The caller navigates the
   * browser (top-level navigation; no fetch).
   */
  loginUrl(returnTo?: string): string {
    const target = returnTo ?? this.currentPath();
    return `/api/auth/login?return_to=${encodeURIComponent(target)}`;
  }

  /** Current SPA location as a same-origin path the backend accepts. */
  private currentPath(): string {
    const { pathname, search } = window.location;
    // The welcome page never needs the query string echoed back into
    // `return_to` (it would carry `login_error` around).
    if (pathname === '/') {
      return '/';
    }
    return pathname + search;
  }

  /**
   * Sign out: revoke the session server-side first and only reset the
   * local state once that succeeded. A failed logout (e.g. 502 while
   * Kanidm is unreachable) propagates to the caller so the UI can keep
   * presenting the user as signed in and offer a retry — the HttpOnly
   * session cookie is still valid in that case. A 401 means the session
   * is already gone server-side, which is a successful sign-out.
   */
  async signOut(): Promise<void> {
    try {
      await apiFetch<void>('/api/auth/logout', {
        method: 'POST',
        ignoreSessionExpired: true,
      });
    } catch (error) {
      if (error instanceof ApiError && error.status === 401) {
        this.resetState();
        return;
      }
      throw error;
    }
    this.resetState();
  }

  /**
   * Run a write operation with automatic step-up: on `reauth_required`
   * the global re-auth modal opens (via 'auth-step-up-open'), the user
   * confirms, a Kanidm re-authentication popup refreshes the write
   * window, and the original operation is retried.
   */
  async withStepUp<T>(operation: () => Promise<T>): Promise<T> {
    try {
      return await operation();
    } catch (error) {
      if (!(error instanceof ApiError) || error.code !== 'reauth_required') {
        throw error;
      }
      return this.runStepUp(operation, error);
    }
  }

  private async runStepUp<T>(
    operation: () => Promise<T>,
    originalError: ApiError
  ): Promise<T> {
    const confirmed = await this.promptForStepUp();
    if (!confirmed) {
      // User cancelled: surface the original reauth_required error.
      throw originalError;
    }

    const outcome = await this.reauthWithKanidm();
    if (!outcome.ok) {
      throw this.reauthFailure(outcome.error, originalError);
    }

    // Pick up the refreshed write window before retrying.
    await this.refresh();
    notificationService.success(msg('Elevated access granted.'));
    return await operation();
  }

  /**
   * Map a failed re-authentication to the error the caller surfaces. A
   * missing admin group is worth its own message; everything else reuses
   * the original reauth_required error.
   */
  private reauthFailure(error: string | null, originalError: ApiError): Error {
    if (error === 'not_admin') {
      const notAdmin = new ApiError(
        'access_denied',
        msg('Your Kanidm account is not a member of a required admin group.'),
        403
      );
      notificationService.error(notAdmin.message);
      return notAdmin;
    }
    notificationService.error(
      msg('Re-authentication failed. Please try again.')
    );
    return originalError;
  }

  /**
   * Ask the modal to confirm. Resolves true on confirm, false on cancel.
   * The event name and payload shape stay compatible with the modal.
   */
  private promptForStepUp(): Promise<boolean> {
    return new Promise((resolve) => {
      this.stepUpResolve = resolve;
      window.dispatchEvent(
        new CustomEvent('auth-step-up-open', {
          detail: { error: null },
          bubbles: true,
          composed: true,
        })
      );
    });
  }

  /** Called by the reauth modal when the user confirms. */
  confirmStepUp(): void {
    this.resolveStepUp(true);
  }

  /** Called by the reauth modal when the user cancels. */
  cancelStepUp(): void {
    this.resolveStepUp(false);
  }

  private resolveStepUp(confirmed: boolean): void {
    const resolve = this.stepUpResolve;
    this.stepUpResolve = null;
    resolve?.(confirmed);
  }

  /**
   * Open the Kanidm re-authentication popup and wait for its outcome. A
   * blocked popup falls back to a full-page redirect through
   * `/api/auth/reauth` (which returns to the current page once Kanidm
   * has re-authenticated the user).
   */
  private reauthWithKanidm(): Promise<{ ok: boolean; error: string | null }> {
    return new Promise((resolve) => {
      const popup = window.open(
        '/api/auth/reauth?popup=1',
        REAUTH_POPUP_NAME,
        REAUTH_POPUP_FEATURES
      );
      if (!popup) {
        window.location.assign(
          `/api/auth/reauth?return_to=${encodeURIComponent(this.currentPath())}`
        );
        resolve({ ok: false, error: null });
        return;
      }

      const cleanup = (): void => {
        window.removeEventListener('message', onMessage);
        window.clearInterval(pollTimer);
        window.clearTimeout(timeoutTimer);
      };

      const onMessage = (event: MessageEvent): void => {
        if (event.origin !== window.location.origin) {
          return;
        }
        const data = event.data as ReauthCompleteMessage | null;
        if (!data || data.type !== 'kanidm-reauth') {
          return;
        }
        cleanup();
        resolve({ ok: data.ok === true, error: data.error ?? null });
      };

      // The popup is closed on `message`; if it disappears without one the
      // user closed it by hand, which counts as a cancel.
      const pollTimer = window.setInterval(() => {
        if (popup.closed) {
          cleanup();
          resolve({ ok: false, error: null });
        }
      }, REAUTH_POLL_MS);

      // A popup that never reports back must not block the operation
      // forever: treat it as a failed re-authentication.
      const timeoutTimer = window.setTimeout(() => {
        cleanup();
        popup.close();
        resolve({ ok: false, error: null });
      }, REAUTH_TIMEOUT_MS);

      window.addEventListener('message', onMessage);
    });
  }

  /**
   * Session expiry handling (countdown hit zero or any API call returned
   * session_expired). On a protected page the browser is sent back through
   * the Kanidm SSO login so it lands where the user was; on the welcome
   * page and the re-auth landing page only the local state is reset, which
   * keeps the redirect from looping.
   */
  async handleSessionExpired(): Promise<void> {
    if (!this.authState.isAuthenticated) {
      return;
    }
    const { pathname } = window.location;
    const returnTo = this.currentPath();
    const onNeutralPage = pathname === '/' || pathname === REAUTH_COMPLETE_PATH;
    this.resetState();
    if (onNeutralPage) {
      notificationService.warning(
        msg('Your session has expired. Please sign in again.')
      );
      return;
    }
    window.location.assign(this.loginUrl(returnTo));
  }
}

export const authService = AuthService.getInstance();
