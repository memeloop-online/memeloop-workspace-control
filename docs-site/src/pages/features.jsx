import React from 'react';
import Layout from '@theme/Layout';
import Link from '@docusaurus/Link';
import Translate, { translate } from '@docusaurus/Translate';
import styles from './index.module.css';

const SECTIONS = [
  {
    title: translate({ id: 'features.workspaces.title', message: 'Workspaces' }),
    body: translate({
      id: 'features.workspaces.body',
      message:
        'Create, start, stop, restart, and delete workspaces built from reviewed templates. Home files persist when a workspace is stopped. Choose a node pool or a specific node, with optional sandboxed runtime classes.',
    }),
    to: '/docs/workspaces',
  },
  {
    title: translate({ id: 'features.credentials.title', message: 'Environment variables and files' }),
    body: translate({
      id: 'features.credentials.body',
      message:
        'Give workspaces the API keys, config files, and SSH keys they need. Define them for the whole organization, one user, or one workspace — and administrators can lock organization-wide items.',
    }),
    to: '/docs/credentials-and-files',
  },
  {
    title: translate({ id: 'features.access.title', message: 'Access' }),
    body: translate({
      id: 'features.access.body',
      message:
        'Open a browser terminal from the console, connect over SSH, or reach workspace ports through authenticated HTTPS mappings — enabled per deployment and template.',
    }),
    to: '/docs/access',
  },
  {
    title: translate({ id: 'features.admin.title', message: 'Settings' }),
    body: translate({
      id: 'features.admin.body',
      message:
        'Search one settings tree for profile, appearance, API keys, image allowlist, templates, members, and quotas — filtered to what you have permission to see. Operation records are a separate view.',
    }),
    to: '/docs/settings',
  },
  {
    title: translate({ id: 'features.api.title', message: 'API' }),
    body: translate({
      id: 'features.api.body',
      message:
        'Automate workspace operations with the REST API: scoped API keys with mandatory expiry, cursor pagination, an SSE event stream, signed webhooks, and an OpenAPI contract served by every deployment.',
    }),
    to: '/docs/api',
  },
  {
    title: translate({ id: 'features.plugins.title', message: 'Plugin development' }),
    body: translate({
      id: 'features.plugins.body',
      message:
        'Extend MWC with sandboxed WebAssembly components: enforce creation policies, intercept API requests, add routes, and render console pages.',
    }),
    to: '/docs/plugin-development',
  },
  {
    title: translate({ id: 'features.security.title', message: 'Security model' }),
    body: translate({
      id: 'features.security.body',
      message: 'Workload and network isolation, supply-chain control, scoped authentication, encryption at rest, and clear deployer responsibilities.',
    }),
    to: '/docs/security-model',
  },
];

export default function Features() {
  return (
    <Layout
      title={translate({ id: 'features.title', message: 'Features' })}
      description={translate({
        id: 'features.description',
        message: 'What Memeloop Workspace Control provides for users, administrators, and integrators',
      })}>
      <main className={styles.features}>
        <h1>
          <Translate id="features.heading">Features</Translate>
        </h1>
        <p>
          <Translate id="features.intro">
            Create workspaces, connect to them, pass in credentials, then manage and
            automate the rest. Each section below starts from a job and links to the
            matching documentation.
          </Translate>
        </p>
        <div className={styles.featureGrid}>
          {SECTIONS.map((section) => (
            <div key={section.title} className={styles.featureCard}>
              <h3>{section.title}</h3>
              <p>{section.body}</p>
              <Link to={section.to}>
                <Translate id="features.readMore">Read more</Translate>
              </Link>
            </div>
          ))}
        </div>
      </main>
    </Layout>
  );
}
