import React from 'react';
import Layout from '@theme/Layout';
import Link from '@docusaurus/Link';
import Translate, { translate } from '@docusaurus/Translate';
import { CredentialPreview, WorkspacePreview } from '@site/src/components/preview/adapters';
import styles from '@site/src/components/preview/preview.module.css';

export default function Preview() {
  return (
    <Layout
      title={translate({ id: 'preview.title', message: 'Product preview' })}
      description={translate({
        id: 'preview.description',
        message: 'A tour of the Memeloop Workspace Control console with demo data',
      })}>
      <header className={styles.hero}>
        <h1 className={styles.heroTitle}>
          <Translate id="preview.heading">Console preview</Translate>
        </h1>
        <p className={styles.heroIntro}>
          <Translate id="preview.intro">
            See what everyday work in MWC looks like: check what your workspaces are doing, and
            see the keys and config files they start with.
          </Translate>
        </p>
        <p className={styles.heroNote}>
          <Translate id="preview.note">
            Try the console with demo data.
          </Translate>
        </p>
      </header>
      <main className={styles.main}>
        <section aria-labelledby="preview-status-heading">
          <h2 className={styles.sectionHeading} id="preview-status-heading">
            <Translate id="preview.status.heading">Workspace status & resources</Translate>
          </h2>
          <p className={styles.sectionCaption}>
            <Translate id="preview.status.caption">
              Pick a workspace to see whether it is running and how much CPU, memory, and storage
              it uses against the limits of its template.
            </Translate>
          </p>
          <WorkspacePreview />
        </section>
        <section aria-labelledby="preview-scopes-heading">
          <h2 className={styles.sectionHeading} id="preview-scopes-heading">
            <Translate id="preview.scopes.heading">Environment variable and file scopes</Translate>
          </h2>
          <p className={styles.sectionCaption}>
            <Translate id="preview.scopes.caption">
              Switch between organization, user, and workspace scopes to see which keys and files
              each level hands to a workspace at start.
            </Translate>
          </p>
          <CredentialPreview />
        </section>
        <section aria-labelledby="preview-next-heading">
          <h2 className={styles.sectionHeading} id="preview-next-heading">
            <Translate id="preview.next.heading">Keep exploring</Translate>
          </h2>
          <p className={styles.sectionCaption}>
            <Translate id="preview.next.caption">
              Follow the quick start to sign in, create a workspace, and give your agent a
              place to work.
            </Translate>
          </p>
          <p>
            <Link className="button button--primary" to="/docs/quickstart">
              <Translate id="home.hero.cta.quickstart">Quick start</Translate>
            </Link>{' '}
            <Link className="button button--secondary" to="/docs/">
              <Translate id="home.hero.cta.docs">Read the docs</Translate>
            </Link>
          </p>
        </section>
      </main>
    </Layout>
  );
}
