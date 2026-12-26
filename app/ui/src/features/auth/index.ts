// Public API for auth feature
export { LoginForm } from './components/login-form.ts';
export { SessionIndicator } from './components/session-indicator.ts';
export { ReauthModal } from './components/reauth-modal.ts';
export { ReauthComplete } from './components/reauth-complete.ts';
export { authService } from './services/auth.service.ts';
export type { AuthState, GroupInfo, User } from './types/auth.types.ts';
