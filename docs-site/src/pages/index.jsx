import React from 'react';
import Layout from '@theme/Layout';
import Link from '@docusaurus/Link';
import useBaseUrl from '@docusaurus/useBaseUrl';
import Translate, { translate } from '@docusaurus/Translate';
import styles from './index.module.css';

const FEATURES = [
  {
    title: translate({ id: 'home.feature.workspaces.title', message: 'Create workspaces for your agents' }),
    body: translate({
      id: 'home.feature.workspaces.body',
      message:
        'Each workspace is an isolated Linux environment from a reviewed template, with a persistent Home volume. Stop it when idle; the files are still there when you start it again.',
    }),
  },
  {
    title: translate({ id: 'home.feature.injections.title', message: 'Pass in keys and config' }),
    body: translate({
      id: 'home.feature.injections.body',
      message:
        'Define environment variables, files, and SSH keys for an organization, a user, or one workspace. MWC injects them when the workspace starts — this is how an agent gets its API keys and tool configuration.',
    }),
  },
  {
    title: translate({ id: 'home.feature.access.title', message: 'Connect your way' }),
    body: translate({
      id: 'home.feature.access.body',
      message:
        'Open a shell in the workspace from your browser, or connect your own tools over SSH. Reach workspace ports through authenticated HTTPS mappings when you need them.',
    }),
  },
  {
    title: translate({ id: 'home.feature.governance.title', message: 'Manage settings in one place' }),
    body: translate({
      id: 'home.feature.governance.body',
      message:
        'Search profile, API keys, templates, members, and quotas across Personal, Organization, and System settings. Operation records have their own entry.',
    }),
  },
  {
    title: translate({ id: 'home.feature.api.title', message: 'Automate with the API' }),
    body: translate({
      id: 'home.feature.api.body',
      message:
        'Create and manage workspaces with the REST API, and subscribe to events and signed webhooks.',
    }),
  },
  {
    title: translate({ id: 'home.feature.plugins.title', message: 'Extend with plugins' }),
    body: translate({
      id: 'home.feature.plugins.body',
      message:
        'Add creation policies, API middleware, routes, and console pages with sandboxed WebAssembly plugins.',
    }),
  },
];

const STORIES = [
  {
    eyebrow: translate({ id: 'home.story.workspaces.eyebrow', message: 'Workspaces' }),
    title: translate({ id: 'home.story.workspaces.title', message: 'Every workspace at a glance' }),
    body: translate({
      id: 'home.story.workspaces.body',
      message:
        'See which workspaces are running and how much CPU, memory, and storage each one uses. Start, stop, restart, or delete from the same screen, and open the event history when something looks off.',
    }),
    points: [
      translate({
        id: 'home.story.workspaces.point.1',
        message: 'Resource usage for the whole organization and per workspace',
      }),
      translate({
        id: 'home.story.workspaces.point.2',
        message: 'Lifecycle actions within the limits set by the workspace template',
      }),
      translate({
        id: 'home.story.workspaces.point.3',
        message: 'Browser terminal in the console, copy-ready SSH commands, and authenticated port mappings',
      }),
    ],
    image: 'img/screenshots/workspaces-desktop.png',
    alt: translate({
      id: 'home.story.workspaces.alt',
      message: 'Workspace list with resource usage and status badges',
    }),
    width: 1440,
    height: 960,
  },
  {
    eyebrow: translate({ id: 'home.story.credentials.eyebrow', message: 'Environment variables and files' }),
    title: translate({ id: 'home.story.credentials.title', message: 'Give agents the keys they need' }),
    body: translate({
      id: 'home.story.credentials.body',
      message:
        'Set an API key or config file once for the whole organization or one user, or set it for a single workspace. MWC delivers it when the workspace starts.',
    }),
    points: [
      translate({
        id: 'home.story.credentials.point.1',
        message: 'Organization, user, and workspace scopes, with locked items for admins',
      }),
      translate({
        id: 'home.story.credentials.point.2',
        message: 'Choose the target path, owner, and permissions for delivered files',
      }),
      translate({
        id: 'home.story.credentials.point.3',
        message: 'Preview which scope a value comes from before you start',
      }),
    ],
    image: 'img/screenshots/credentials-desktop.png',
    alt: translate({
      id: 'home.story.credentials.alt',
      message: 'Environment variables and files editor',
    }),
    width: 1440,
    height: 960,
    reversed: true,
  },
  {
    eyebrow: translate({ id: 'home.story.mobile.eyebrow', message: 'Anywhere' }),
    title: translate({ id: 'home.story.mobile.title', message: 'Full control from any screen' }),
    body: translate({
      id: 'home.story.mobile.body',
      message:
        'The console is responsive end to end: meters, search, lifecycle actions, and terminals stay usable on narrow displays, so a phone is enough to unblock a teammate.',
    }),
    points: [
      translate({
        id: 'home.story.mobile.point.1',
        message: 'Adaptive layout from wide dashboards down to handset widths',
      }),
      translate({
        id: 'home.story.mobile.point.2',
        message: 'Keyboard-navigable controls and accessible contrast in both themes',
      }),
    ],
    image: 'img/screenshots/workspaces-mobile.png',
    alt: translate({
      id: 'home.story.mobile.alt',
      message: 'Workspace navigation on mobile',
    }),
    width: 390,
    height: 1154,
    narrow: true,
  },
];

function StorySection({ story }) {
  const imageUrl = useBaseUrl(story.image);
  return (
    <section
      className={
        story.reversed ? `${styles.story} ${styles.storyReversed}` : styles.story
      }>
      <div className={styles.storyCopy}>
        <p className={styles.eyebrow}>{story.eyebrow}</p>
        <h2 className={styles.storyTitle}>{story.title}</h2>
        <p className={styles.storyBody}>{story.body}</p>
        <ul className={styles.storyPoints}>
          {story.points.map((point) => (
            <li key={point}>{point}</li>
          ))}
        </ul>
      </div>
      <div className={story.narrow ? `${styles.storyFrame} ${styles.storyFrameNarrow}` : styles.storyFrame}>
        <img
          src={imageUrl}
          alt={story.alt}
          width={story.width}
          height={story.height}
          loading="lazy"
          className={styles.storyImage}
        />
      </div>
    </section>
  );
}

export default function Home() {
  return (
    <Layout
      title={translate({ id: 'home.title', message: 'Memeloop Workspace Control' })}
      description={translate({
        id: 'home.description',
        message: 'An open-source cloud workspace that gives AI coding agents a Linux environment to work in',
      })}>
      <header className={styles.hero}>
        <div className={styles.heroInner}>
          <p className={styles.heroBadge}>
            <Translate id="home.hero.badge">Open-source cloud workspaces for AI agents</Translate>
          </p>
          <h1 className={styles.heroTitle}>
            <Translate id="home.hero.title">Memeloop Workspace Control</Translate>
          </h1>
          <p className={styles.heroTagline}>
            <Translate id="home.hero.tagline">
              Give your coding agent — Codex CLI or another — a Linux environment to work in:
              open a project, run commands, install tools. Open a browser terminal or connect
              over SSH to step in; Home files stay put when the workspace is stopped.
            </Translate>
          </p>
          <div className={styles.heroButtons}>
            <Link className="button button--primary button--lg" to="/docs/quickstart">
              <Translate id="home.hero.cta.quickstart">Quick start</Translate>
            </Link>
            <Link className="button button--secondary button--lg" to="/preview">
              <Translate id="home.hero.cta.preview">Try the preview</Translate>
            </Link>
            <Link className="button button--outline button--lg" to="/docs/">
              <Translate id="home.hero.cta.docs">Read the docs</Translate>
            </Link>
          </div>
        </div>
      </header>
      <main>
        <div className={styles.stories}>
          {STORIES.map((story) => (
            <StorySection key={story.title} story={story} />
          ))}
        </div>
        <section className={styles.features}>
          <p className={styles.eyebrow}>
            <Translate id="home.features.eyebrow">Platform</Translate>
          </p>
          <h2 className={styles.featuresTitle}>
            <Translate id="home.features.title">Built for users, admins, and integrators</Translate>
          </h2>
          <div className={styles.featureGrid}>
            {FEATURES.map((feature) => (
              <div key={feature.title} className={styles.featureCard}>
                <h3>{feature.title}</h3>
                <p>{feature.body}</p>
              </div>
            ))}
          </div>
        </section>
        <section className={styles.ctaBand}>
          <h2 className={styles.ctaTitle}>
            <Translate id="home.cta.title">Give your agents a place to work</Translate>
          </h2>
          <p className={styles.ctaBody}>
            <Translate id="home.cta.body">
              Sign in, create a workspace, and hand your agent a place to work — the quick start
              walks you through it. Or click through the console preview first.
            </Translate>
          </p>
          <div className={styles.heroButtons}>
            <Link className="button button--primary button--lg" to="/docs/quickstart">
              <Translate id="home.hero.cta.quickstart">Quick start</Translate>
            </Link>
            <Link className="button button--secondary button--lg" to="/preview">
              <Translate id="home.hero.cta.preview">Try the preview</Translate>
            </Link>
          </div>
        </section>
      </main>
    </Layout>
  );
}
