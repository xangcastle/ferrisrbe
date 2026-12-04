import { type User, UserManager } from "oidc-client-ts";

type EnvConfig = {
  OIDC_ISSUER?: string;
  OIDC_CLIENT_ID?: string;
};

/** What the user menu shows, from the ID token's standard claims. */
export type Profile = {
  name?: string;
  preferred_username?: string;
  email?: string;
};

const envConfig = (): EnvConfig => {
  const tag = document.getElementById("env-config");
  if (!tag?.textContent) return {};
  try {
    return JSON.parse(tag.textContent) as EnvConfig;
  } catch {
    return {};
  }
};

const config = envConfig();

/**
 * Null when the server names no OIDC issuer: the UI then runs without login.
 * The redirect comes back to the site's root, which the client of a
 * Keycloak realm already accepts, and the page the user was on travels in
 * the state.
 */
const manager = config.OIDC_ISSUER
  ? new UserManager({
      authority: config.OIDC_ISSUER,
      client_id: config.OIDC_CLIENT_ID ?? "ferris-rbe-ui",
      redirect_uri: `${location.origin}/`,
      post_logout_redirect_uri: `${location.origin}/`,
      scope: "openid profile email",
      automaticSilentRenew: false,
    })
  : null;

/** Whether the UI signs in at all. */
export const signsIn = manager !== null;

let user: User | null = null;
let renewing: Promise<User | null> | null = null;

export const login = (): Promise<void> =>
  manager
    ? manager.signinRedirect({
        state: location.pathname + location.search + location.hash,
      })
    : Promise.resolve();

export const logout = (): Promise<void> =>
  manager ? manager.signoutRedirect() : Promise.resolve();

export const profile = (): Profile | undefined =>
  user?.profile as Profile | undefined;

/**
 * Signs in before the UI renders, as keycloak-js's `login-required` did:
 * finishes a redirect that came back with a code, or rejects one that came
 * back with an error (a user the issuer does not let in, a cancelled login)
 * instead of sending the user straight back, leaving the site's root so a
 * reload starts over, reuses the tab's session,
 * renews it with its refresh token, or else sends the user to the issuer,
 * and then never resolves, since the page is going away.
 */
export const initAuth = async (): Promise<void> => {
  if (!manager) return;
  const params = new URLSearchParams(location.search);
  if ((params.has("code") || params.has("error")) && params.has("state")) {
    try {
      user = await manager.signinRedirectCallback();
    } catch (error) {
      history.replaceState(null, "", "/");
      throw error;
    }
    const back = typeof user.state === "string" ? user.state : "/";
    history.replaceState(null, "", back);
    return;
  }
  user = await manager.getUser();
  if (user && !user.expired) return;
  if (user?.refresh_token && (await renew())) return;
  await login();
  return new Promise<void>(() => {});
};

/** One refresh at a time, so concurrent requests share its new tokens. */
const renew = (): Promise<User | null> => {
  if (!manager) return Promise.resolve(null);
  renewing ??= manager
    .signinSilent()
    .then((renewed) => (user = renewed))
    .catch(() => null)
    .finally(() => (renewing = null));
  return renewing;
};

/**
 * An access token valid for 30 more seconds, renewed first when needed;
 * undefined without login or when it can no longer be renewed.
 */
export const freshToken = async (): Promise<string | undefined> => {
  if (!manager) return undefined;
  if (!user || (user.expires_in ?? 0) < 30) await renew();
  return user && !user.expired ? user.access_token : undefined;
};

/** The Authorization header for the API; sends the user to sign in again when the session cannot be renewed. */
export const authHeader = async (): Promise<Record<string, string>> => {
  if (!manager) return {};
  const token = await freshToken();
  if (!token) {
    await login();
    return {};
  }
  return { Authorization: `Bearer ${token}` };
};
