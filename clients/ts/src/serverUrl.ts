/** Resolve an API route relative to the server's optional reverse-proxy prefix. */
export function serverRoute(baseUrl: string, path: string): URL {
  const base = new URL(baseUrl);
  base.pathname = base.pathname.replace(/\/+$/, "") + "/";
  return new URL(path.replace(/^\//, ""), base);
}
