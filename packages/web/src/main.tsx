import { attachBrowserReconnectListeners } from "@stead/client/browser";
import { createBrowserStorage } from "@stead/client/browser-storage";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { App } from "./app.tsx";
import { APP_BUILD } from "./build.ts";
import {
	createBrowserEnvironmentDialer,
	EnvironmentConnections,
	readSessionStorage,
} from "./connections.ts";
import { createBrowserRouter } from "./router.ts";

const rootElement = document.getElementById("root");
if (rootElement === null) {
	throw new Error("missing #root container");
}

const store = new EnvironmentConnections({
	build: APP_BUILD,
	storage: () => createBrowserStorage(),
	pageOrigin: window.location.origin,
	sessionStorage: readSessionStorage(window),
	reload: () => window.location.reload(),
	createDialer: createBrowserEnvironmentDialer,
	attachReconnect: attachBrowserReconnectListeners,
});
void store.start();

const router = createBrowserRouter(window);

createRoot(rootElement).render(
	<StrictMode>
		<App store={store} router={router} />
	</StrictMode>,
);
