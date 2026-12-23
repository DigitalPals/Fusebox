# Privacy

Last updated: 23 December 2026

Fusebox is self-hosted. The developer runs no service that receives your data.

## The Fusebox server

Fusebox is open-source software that you run yourself. It keeps its configuration, account
sign-ins, request statistics and usage history on the machine it runs on. It sends requests to
the AI providers you configure, and notifications to the destinations you set up (web push,
webhooks). It sends nothing to the developer.

## The withdrawn iPhone and Android apps

The apps (“Fusebox - Subscription Proxy”) were withdrawn on 23 December 2026 and get no more updates.
A copy that is still installed can go on reading your server, but newer Fusebox versions send it no
notifications.

- **On your phone** it keeps the address of your Fusebox server, its management key, its settings and
  the last data shown to the widgets: in the iOS Keychain, or encrypted under an Android Keystore key.
  In Settings, tap **Disconnect from this server** before you delete the app: iOS can keep Keychain
  data after an app is gone.
- **It talks to** your own server. It gets no notifications any more: the push relay they went through
  (`push.whombat.com`) is switched off since the same day, and receives and sends nothing. An Android
  copy may still look for updates at `download.cybex.net`, where there are none. The apps have no analytics, advertising or tracking.

## Children

Fusebox is a tool for developers and isn't directed at children.

## Changes and contact

Changes to this page are made in this repository, so its history shows every change. Questions
about privacy: open an issue at
[github.com/DigitalPals/Fusebox/issues](https://github.com/DigitalPals/Fusebox/issues).
