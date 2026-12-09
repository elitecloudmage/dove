#!/usr/bin/env node
// Regenerates `crates/dove-llm/src/catalog/providers.json` from a checkout
// of the upstream catalog (MIT; see `crates/dove-llm/THIRD_PARTY.md`): the
// compiled auth and provider rules (`packages/catalog/src/compat/rules.json`),
// the sign-in order (`rules/auth/_order.kdl`) and the bundled model rows
// (`packages/catalog/src/models.json`).
//
//   node crates/dove-llm/scripts/gen_providers.mjs <upstream checkout>
//
// The auth entries are the upstream's compiled shapes verbatim (camelCase),
// so `catalog/spec.rs` mirrors `packages/catalog/src/compat/types.ts`. dove's
// own additions (API-key logins the upstream leaves to the environment, base
// URLs of providers it bundles no models for, providers split off its own:
// the Anthropic API beside the Claude subscription) are the tables below.

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const checkout = process.argv[2];
if (!checkout) {
	console.error("usage: gen_providers.mjs <upstream checkout>");
	process.exit(2);
}
const catalogSrc = path.join(checkout, "packages/catalog/src");
/** The upstream app's command name: its texts name it, and so do its own OAuth clients. */
const app = Object.keys(JSON.parse(fs.readFileSync(path.join(checkout, "packages/coding-agent/package.json"), "utf8")).bin)[0];
const out = path.join(path.dirname(fileURLToPath(import.meta.url)), "../src/catalog/providers.json");

const rules = JSON.parse(fs.readFileSync(path.join(catalogSrc, "compat/rules.json"), "utf8"));
const order = fs
	.readFileSync(path.join(catalogSrc, "compat/rules/auth/_order.kdl"), "utf8")
	.replace(/\/\/.*$/gm, "")
	.match(/"[^"]+"/g)
	.map(s => s.slice(1, -1));

// ---------------------------------------------------------------------------
// models.json decoding (`model-catalog-format.ts`).

function loadModels() {
	const data = JSON.parse(fs.readFileSync(path.join(catalogSrc, "models.json"), "utf8"));
	if (data.version !== 1) throw new Error(`unsupported models.json version ${data.version}`);
	const values = [];
	const decoded = [];
	const decodeObject = (object, node) => {
		for (let i = 0; i < node[1].length; i += 2) object[data.keys[node[1][i]]] = decode(node[1][i + 1]);
		const shape = data.booleanShapes[node[2]];
		for (let i = 0; i < shape.length; i++) object[data.keys[shape[i]]] = ((node[3][i >>> 5] >>> i % 32) & 1) !== 0;
	};
	const decode = value => {
		if (!Array.isArray(value)) return value;
		const id = value[0];
		if (id === -1) return undefined;
		if (decoded[id]) return values[id];
		const node = data.nodes[id];
		let result;
		if (node[0] === 1) result = node[1].map(decode);
		else {
			result = {};
			decodeObject(result, node);
		}
		values[id] = result;
		decoded[id] = true;
		return result;
	};
	const bases = new Map(data.compat);
	const providers = {};
	for (const [provider, constants, rows] of data.providers) {
		const shared = decode(constants);
		const models = {};
		for (const [id, encoded, delta] of rows) {
			const model = { id, ...shared };
			decodeObject(model, data.nodes[encoded[0]]);
			if (delta) {
				const compat = { ...(decode(bases.get(model.api)) ?? {}) };
				for (const key of delta[0]) delete compat[data.keys[key]];
				Object.assign(compat, decode(delta[1]));
				model.compat = compat;
			}
			models[id] = model;
		}
		providers[provider] = models;
	}
	return providers;
}

const allModels = loadModels();

// ---------------------------------------------------------------------------
// dove's tables.

/** Providers whose models come from the bundled snapshot (`catalog/bundled.rs`,
 * `catalog/codex.rs`). */
const BUNDLED_PROVIDERS = new Set(["anthropic", "openai", "google", "openrouter", "openai-codex"]);

/** Wires that aren't chat (images, speech, embeddings, routing judges, search). */
const NON_CHAT_APIS = new Set([
	"openai-images",
	"openai-speech",
	"openai-transcriptions",
	"openai-embeddings",
	"openai-decisions",
	"google-decisions",
	"openrouter-decisions",
	"openrouter-images",
	"openrouter-video",
	"openrouter-rerank",
	"xai-tts",
	"local-inference",
]);
// `judge` rows (System One typed-question APIs) aren't chat, and dove has no
// client for them.
const NON_CHAT_KINDS = new Set(["image", "tts", "stt", "embedding", "video", "rerank", "judge"]);
/** Providers left out: those that only serve judge rows, and accounts that
 * sign in with a client registered for the upstream app itself. */
const LEFT_OUT = new Set(["typesafe", "liquid", "nace"]);
const leftOut = id => LEFT_OUT.has(id) || authById[id]?.login?.clientId?.value === app;

/** Wire and base URL of providers the upstream bundles no chat rows for (from
 * `provider-models/*.ts` and `cache-provider-id.ts`). */
const ROUTES = {
	openrouter: { api: "openai-completions", baseUrl: "https://openrouter.ai/api/v1" },
	siliconflow: { api: "openai-completions", baseUrl: "https://api.siliconflow.com/v1" },
	"siliconflow-cn": { api: "openai-completions", baseUrl: "https://api.siliconflow.cn/v1" },
	"charm-hyper": { api: "openai-completions", baseUrl: "https://hyper.charm.land/v1" },
	litellm: { api: "openai-completions", baseUrl: "http://localhost:4000/v1", baseUrlEnv: ["LITELLM_BASE_URL"] },
	ollama: { api: "openai-responses", baseUrl: "http://127.0.0.1:11434/v1", baseUrlEnv: ["OLLAMA_BASE_URL", "OLLAMA_HOST"] },
	"lm-studio": { api: "openai-completions", baseUrl: "http://127.0.0.1:1234/v1", baseUrlEnv: ["LM_STUDIO_BASE_URL"] },
	"llama.cpp": { api: "openai-responses", baseUrl: "http://127.0.0.1:8080/v1", baseUrlEnv: ["LLAMA_CPP_BASE_URL"] },
	vllm: { api: "openai-completions", baseUrl: "http://127.0.0.1:8000/v1", baseUrlEnv: ["VLLM_BASE_URL"] },
	otari: { api: "openai-completions", baseUrl: "https://api.otari.ai/api/v1", baseUrlEnv: ["OTARI_BASE_URL"] },
	"singularityapi-dev": { api: "openai-completions", baseUrl: "https://api.singularityapi.dev/v1" },
	"singularityapi-tech": { api: "openai-completions", baseUrl: "https://api.singularityapi.tech/v1" },
	"factory-droid": { api: "factory-droid-agent", baseUrl: "https://api.factory.ai" },
	"kimi-code": { api: "openai-completions", baseUrl: "https://api.kimi.com/coding/v1" },
	tavily: { api: "web-search", baseUrl: "https://api.tavily.com" },
	kagi: { api: "web-search", baseUrl: "https://kagi.com/api/v0" },
	exa: { api: "web-search", baseUrl: "https://api.exa.ai" },
	parallel: { api: "web-search", baseUrl: "https://api.parallel.ai" },
	// The zai provider's GLM rows ride Anthropic Messages; its key check and
	// model list use the OpenAI-compatible coding endpoint.
	zai: { api: "anthropic-messages", baseUrl: "https://api.z.ai/api/anthropic", modelsUrl: "https://api.z.ai/api/coding/paas/v4/models" },
	"minimax-code": { api: "anthropic-messages", baseUrl: "https://api.minimax.io/anthropic" },
	"minimax-code-cn": { api: "anthropic-messages", baseUrl: "https://api.minimaxi.com/anthropic" },
	// [INFERENCE] Ollama Cloud's OpenAI-compatible endpoint stands in for
	// the upstream's native `ollama-chat` wire, which dove doesn't speak.
	"ollama-cloud": { api: "openai-completions", baseUrl: "https://ollama.com/v1", modelApi: "openai-completions" },
};

/** Discovery kinds of the local engines (dove's `catalog/discovery.rs`). */
const LOCAL_DISCOVERY = { ollama: "ollama", "lm-studio": "lm-studio", "llama.cpp": "llama.cpp", vllm: "models" };

/** API-key logins dove offers where the upstream reads the key from the
 * environment only, or beside its own login. */
const EXTRA_LOGINS = {
	"anthropic-api": {
		kind: "api-key",
		authUrl: "https://console.anthropic.com/settings/keys",
		instructions: "Create or copy an API key in the Anthropic Console",
		prompt: "Paste your Anthropic API key",
		placeholder: "sk-ant-...",
		validate: { kind: "models-endpoint", label: "Anthropic", url: "https://api.anthropic.com/v1/models?limit=1000" },
	},
	openai: {
		kind: "api-key",
		authUrl: "https://platform.openai.com/api-keys",
		instructions: "Create or copy an API key in the OpenAI dashboard",
		prompt: "Paste your OpenAI API key",
		placeholder: "sk-...",
		validate: { kind: "models-endpoint", label: "OpenAI", url: "https://api.openai.com/v1/models" },
	},
	google: {
		kind: "api-key",
		authUrl: "https://aistudio.google.com/apikey",
		instructions: "Create or copy an API key in Google AI Studio",
		prompt: "Paste your Gemini API key",
		placeholder: "AIza...",
		validate: {
			kind: "models-endpoint",
			label: "Google",
			url: "https://generativelanguage.googleapis.com/v1beta/models?pageSize=1000",
		},
	},
	openrouter: {
		kind: "api-key",
		authUrl: "https://openrouter.ai/settings/keys",
		instructions: "Create or copy an API key on OpenRouter",
		prompt: "Paste your OpenRouter API key",
		placeholder: "sk-or-...",
		validate: { kind: "models-endpoint", label: "OpenRouter", url: "https://openrouter.ai/api/v1/key" },
	},
	groq: {
		kind: "api-key",
		authUrl: "https://console.groq.com/keys",
		instructions: "Create or copy an API key in the Groq console",
		prompt: "Paste your Groq API key",
		placeholder: "gsk_...",
		validate: { kind: "models-endpoint", label: "Groq", url: "https://api.groq.com/openai/v1/models" },
	},
	mistral: {
		kind: "api-key",
		authUrl: "https://console.mistral.ai/api-keys",
		instructions: "Create or copy an API key in the Mistral console",
		prompt: "Paste your Mistral API key",
		placeholder: "...",
		validate: { kind: "models-endpoint", label: "Mistral", url: "https://api.mistral.ai/v1/models" },
	},
	minimax: {
		kind: "api-key",
		authUrl: "https://platform.minimax.io/user-center/basic-information/interface-key",
		instructions: "Copy your MiniMax API key",
		prompt: "Paste your MiniMax API key",
		placeholder: "...",
		validate: { kind: "anthropic-messages", label: "MiniMax", baseUrl: "https://api.minimax.io/anthropic", model: "MiniMax-M3" },
	},
	aimlapi: {
		kind: "api-key",
		authUrl: "https://aimlapi.com/app/keys",
		instructions: "Copy your AIML API key",
		prompt: "Paste your AIML API key",
		placeholder: "...",
		validate: { kind: "models-endpoint", label: "AIML API", url: "https://api.aimlapi.com/v1/models" },
	},
};

/** Sign-in roster positions dove adds after the upstream's `_order.kdl`. */
const EXTRA_ORDER = ["openai", "google", "groq", "minimax", "aimlapi"];

/** Providers dove splits off an upstream provider, each listed right after it:
 * the copy takes the API-key login (`EXTRA_LOGINS`) and reads the API-key
 * variables, keeps the original's wire, base URL and default model (the
 * bundled snapshot's rows serve both, `catalog/bundled.rs`), and the original
 * keeps its subscription sign-in, falling back to those variables without
 * one. Both can then be signed in at once. */
const SPLITS = { "anthropic-api": { from: "anthropic", name: "Anthropic API", env: ["ANTHROPIC_API_KEY"] } };

/** Names dove shows in place of the upstream's. */
const NAMES = { anthropic: "Claude (Pro/Max)" };

/** Environment variables dove reads beyond the upstream's rules. */
const EXTRA_ENV = {
	google: ["GEMINI_API_KEY", "GOOGLE_API_KEY"],
	"lm-studio": ["LM_STUDIO_API_KEY"],
	ollama: ["OLLAMA_API_KEY"],
};
/** Request headers resolved at runtime (`auth::hooks` HEADERS), sent with
 * every request and key check of the provider. */
const HEADERS_HOOKS = {
	"cline-pass": "cline-pass-client",
	coreweave: "coreweave-project",
};

/** Models a provider serves that the upstream doesn't bundle, with the
 * prices the provider publishes (each with where they were read), in the
 * upstream's row shape. An upstream row of the same id wins. */
const EXTRA_MODELS = {
	coralbricks: [
		// Standard tier, read 2026-12-09 from https://www.coralbricks.ai/pricing and
		// https://inference.coralbricks.ai/v1/models: $0.19 input, $0.008 cached
		// read, $0.60 output per 1M tokens; no cache write (written tokens pay
		// the input price).
		{
			id: "deepseek-v4.1-flash",
			name: "DeepSeek V4.1 Flash Standard",
			api: "openai-completions",
			baseUrl: "https://inference.coralbricks.ai/v1",
			contextWindow: 1048576,
			maxTokens: 393216,
			input: ["text", "image"],
			reasoning: true,
			thinking: { mode: "effort", efforts: ["low", "high", "max"] },
			cost: { input: 0.19, output: 0.6, cacheRead: 0.008, cacheWrite: 0.19 },
			compat: { maxTokensField: "max_tokens", thinkingFormat: "openai" },
		},
	],
};

/** The upstream's `wireModelIdMode`s (`fireworks-model-id.ts`,
 * `cline-pass-model-id.ts`): dove keys these rows by the id the gateway
 * serves, the same id discovery lists. */
function wireId(model) {
	const mode = model.compat?.wireModelIdMode;
	const id = model.id;
	const dotted = text => text.replace(/(?<=\d)\.(?=\d)/g, "p");
	switch (mode) {
		case "fireworks":
			return id.startsWith("accounts/fireworks/models/") ? id : `accounts/fireworks/models/${dotted(id)}`;
		case "firepass":
			return id.startsWith("accounts/fireworks/routers/") ? id : `accounts/fireworks/routers/${dotted(id)}`;
		case "cline-pass":
			return id.startsWith("cline-pass/") ? id : `cline-pass/${id}`;
		default:
			return id;
	}
}

const EXTRA_OAUTH_ENV = {
	anthropic: ["ANTHROPIC_OAUTH_TOKEN"],
	"openai-codex": ["OPENAI_CODEX_OAUTH_TOKEN"],
};

/** Authorize parameters dove sends in place of the upstream's: ChatGPT's
 * login presents the Codex CLI's `originator` (what dove's own login always
 * sent). */
const AUTHORIZE_PARAMS = { "openai-codex": { originator: "codex_cli_rs" } };

/** Text dove shows (instructions, warnings) names dove where the upstream
 * names itself. */
const ownName = text => text.replace(new RegExp(`\\b(?:${app}|${app.toUpperCase()})\\b`, "g"), "dove");

function asDove(id, login) {
	const out = { ...login };
	if (AUTHORIZE_PARAMS[id] && out.authorizeParams) out.authorizeParams = { ...out.authorizeParams, ...AUTHORIZE_PARAMS[id] };
	for (const key of ["instructions", "prompt"]) if (typeof out[key] === "string") out[key] = ownName(out[key]);
	return out;
}

// ---------------------------------------------------------------------------

const authById = Object.fromEntries(rules.auth.providers.map(entry => [entry.id, entry]));
const ids = [...new Set([...order, ...rules.auth.providers.map(entry => entry.id), ...Object.keys(rules.providers)])].filter(
	id => !leftOut(id),
);
const roster = [...order, ...EXTRA_ORDER.filter(id => !order.includes(id))].filter(id => !leftOut(id));
for (const [id, split] of Object.entries(SPLITS)) roster.splice(roster.indexOf(split.from) + 1, 0, id);

const isChat = model =>
	!NON_CHAT_APIS.has(model.api) &&
	!NON_CHAT_KINDS.has(model.kind) &&
	model.kind !== "search" &&
	model.supportsTools !== false;

function route(id, models) {
	const counts = new Map();
	for (const model of models) {
		const key = `${model.api}\u0000${model.baseUrl ?? ""}`;
		counts.set(key, (counts.get(key) ?? 0) + 1);
	}
	const best = [...counts].sort((a, b) => b[1] - a[1] || (a[0] < b[0] ? -1 : 1))[0];
	const fromModels = best ? { api: best[0].split("\u0000")[0], baseUrl: best[0].split("\u0000")[1] || undefined } : {};
	return { ...fromModels, ...(ROUTES[id] ?? {}) };
}

function compactModel(model, providerRoute) {
	const row = { id: wireId(model) };
	if (model.kind) row.kind = model.kind;
	if (row.id !== model.id || (model.name && model.name !== model.id)) row.name = model.name || model.id;
	if (model.api !== providerRoute.api) row.api = model.api;
	if (model.baseUrl && model.baseUrl !== providerRoute.baseUrl) row.baseUrl = model.baseUrl;
	if (model.contextWindow) row.contextWindow = model.contextWindow;
	if (model.maxTokens) row.maxTokens = model.maxTokens;
	if (Array.isArray(model.input) && model.input.includes("image")) row.images = true;
	if (model.reasoning) row.reasoning = true;
	if (model.thinking?.mode) row.thinking = { mode: model.thinking.mode, efforts: model.thinking.efforts ?? [] };
	const cost = model.cost ?? {};
	if (cost.input || cost.output || cost.cacheRead || cost.cacheWrite) {
		row.cost = {
			input: cost.input ?? 0,
			output: cost.output ?? 0,
			cacheRead: cost.cacheRead ?? 0,
			cacheWrite: cost.cacheWrite ?? 0,
		};
	}
	const compat = {};
	const source = model.compat ?? {};
	if (source.maxTokensField) compat.maxTokensField = source.maxTokensField;
	if (source.supportsDeveloperRole === true) compat.developerRole = true;
	if (source.thinkingFormat) compat.thinkingFormat = source.thinkingFormat;
	if (source.supportsReasoningEffort === false) compat.reasoningEffort = false;
	if (Object.keys(compat).length) row.compat = compat;
	if (model.headers && Object.keys(model.headers).length) row.headers = model.headers;
	return row;
}

function discoveryFor(id, entry, providerRoute, auth) {
	// The bundled snapshot lists these providers' models; local engines are
	// probed whether or not the upstream declares discovery for them.
	if (BUNDLED_PROVIDERS.has(id)) return undefined;
	if (!entry?.discovery && !LOCAL_DISCOVERY[id]) return undefined;
	const discovery = { label: entry?.discovery?.label ?? id };
	if (entry?.discovery?.allowUnauthenticated || entry?.allowUnauthenticated) discovery.allowUnauthenticated = true;
	if (entry?.discovery?.oauthProvider) discovery.oauthProvider = entry.discovery.oauthProvider;
	const local = LOCAL_DISCOVERY[id];
	const api = providerRoute.api;
	const base = providerRoute.baseUrl?.replace(/\/+$/, "");
	const validate = auth?.login?.kind === "api-key" ? auth.login.validate : undefined;
	if (local) {
		discovery.kind = local;
	} else if (ROUTES[id]?.modelsUrl) {
		discovery.kind = "models";
		discovery.url = ROUTES[id].modelsUrl;
	} else if (validate?.kind === "models-endpoint" && validate.url && !validate.url.endsWith("/me")) {
		discovery.kind = api === "anthropic-messages" ? "anthropic-models" : "models";
		discovery.url = validate.url;
	} else if (base && (api === "openai-completions" || api === "openai-responses")) {
		discovery.kind = "models";
		discovery.url = `${base}/models`;
	} else if (base && api === "anthropic-messages") {
		discovery.kind = "anthropic-models";
		discovery.url = `${base}/v1/models`;
	} else if (base && api === "google-generative-ai") {
		discovery.kind = "google-models";
		discovery.url = `${base}/models`;
	} else {
		// Discovery through the provider's own protocol (Copilot, Cursor, Code
		// Assist, ...), implemented next to its wire.
		discovery.kind = "custom";
	}
	return discovery;
}

const providers = [];
for (const id of ids) {
	const entry = rules.providers[id];
	const auth = authById[id];
	if (!entry && !auth) continue;
	const extra = (EXTRA_MODELS[id] ?? []).filter(row => !allModels[id]?.[row.id]);
	const rows = [...Object.values(allModels[id] ?? {}), ...extra].filter(isChat);
	const providerRoute = route(id, rows);
	const spec = { id, name: NAMES[id] ?? auth?.name ?? entry?.discovery?.label ?? id };
	const position = roster.indexOf(id);
	if (position >= 0) spec.order = position;
	if (auth?.showInLoginList === false) spec.showInLoginList = false;
	if (auth?.available === false) spec.available = false;
	for (const key of [
		"loginWarning",
		"disabled",
		"storeAs",
		"result",
		"expiry",
		"apiKeyFormat",
		"orgScopedIdentity",
		"loginSubscription",
		"allowsMissingApiKey",
		"pasteCode",
		"callbackPort",
	]) {
		if (auth?.[key] !== undefined && auth[key] !== false) spec[key] = key === "loginWarning" ? ownName(auth[key]) : auth[key];
	}
	const splits = Object.values(SPLITS).some(split => split.from === id);
	const env = [...(entry?.envVars ?? []), ...(auth?.env?.vars ?? []), ...(EXTRA_ENV[id] ?? [])];
	const oauthEnv = [...(auth?.oauthTokenEnv ?? []), ...(EXTRA_OAUTH_ENV[id] ?? [])];
	if (oauthEnv.length) spec.oauthTokenEnv = [...new Set(oauthEnv)];
	// A subscription its split shares the key variables with names its token
	// variable first; without a subscription credential the key still serves it,
	// as before the split (env-only setups keep working).
	const listed = splits ? [...oauthEnv, ...env] : env;
	if (listed.length) spec.env = [...new Set(listed)];
	if (auth?.env?.hook) spec.envHook = auth.env.hook;
	if (auth?.nativeAuthApis?.length) spec.nativeAuthApis = auth.nativeAuthApis;
	if (providerRoute.api) spec.api = providerRoute.api;
	if (providerRoute.baseUrl) spec.baseUrl = providerRoute.baseUrl;
	if (providerRoute.baseUrlEnv) spec.baseUrlEnv = providerRoute.baseUrlEnv;
	if (HEADERS_HOOKS[id]) spec.headersHook = HEADERS_HOOKS[id];
	const discovery = discoveryFor(id, entry, providerRoute, auth);
	if (discovery) spec.discovery = discovery;
	const judge = allModels[id]?.[entry?.defaultModel]?.kind === "judge";
	if (entry?.defaultModel && !judge) spec.defaultModel = entry.defaultModel;
	const logins = [];
	if (auth?.login) logins.push(asDove(id, auth.login));
	if (EXTRA_LOGINS[id]) logins.push(EXTRA_LOGINS[id]);
	if (logins.length) spec.auth = logins;
	if (auth?.refresh) spec.refresh = auth.refresh;
	if (!BUNDLED_PROVIDERS.has(id) && rows.length) {
		const modelApi = ROUTES[id]?.modelApi;
		const routed = modelApi ? rows.map(row => ({ ...row, api: modelApi, baseUrl: providerRoute.baseUrl })) : rows;
		spec.models = routed.sort((a, b) => (a.id < b.id ? -1 : a.id > b.id ? 1 : 0)).map(row => compactModel(row, providerRoute));
	}
	providers.push(spec);
}

for (const [id, split] of Object.entries(SPLITS)) {
	const from = providers.find(spec => spec.id === split.from);
	if (!from) throw new Error(`${id} splits off ${split.from}, which has no rule`);
	const spec = { id, name: split.name, order: roster.indexOf(id) };
	if (from.apiKeyFormat) spec.apiKeyFormat = from.apiKeyFormat;
	spec.env = split.env;
	for (const key of ["api", "baseUrl", "defaultModel"]) if (from[key] !== undefined) spec[key] = from[key];
	spec.auth = [EXTRA_LOGINS[id]];
	providers.push(spec);
}

providers.sort((a, b) => (a.order ?? 1e9) - (b.order ?? 1e9) || (a.id < b.id ? -1 : 1));
const missing = roster.filter(id => !providers.some(spec => spec.id === id));
if (missing.length) throw new Error(`roster ids without a rule: ${missing.join(", ")}`);
fs.writeFileSync(out, `${JSON.stringify({ source: "be96cff", providers })}\n`);
console.log(`${providers.length} providers, ${providers.reduce((n, p) => n + (p.models?.length ?? 0), 0)} models → ${out}`);
