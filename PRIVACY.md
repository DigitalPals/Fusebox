# Privacy

Last updated: 23 December 2026

Fusebox is self-hosted. The developer runs no service that receives your data, except the push relay
of the withdrawn phone apps (below), which can't read your notifications.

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
- **It talks to** your own server and, if you turned notifications on, to Apple's or Google's push
  service and the push relay at `https://push.whombat.com`. Android copies installed outside Google
  Play also ask `download.cybex.net` for updates. The apps have no analytics, advertising or tracking.
- **The push relay** keeps a device's push token, its platform and environment, and a SHA-256 hash of
  each random handle it gave out, with when each was last used. It forgets a handle that is unused for
  180 days, and a token Apple or Google reports as no longer valid. Notifications are encrypted between
  your server and your phone, so it can't read them. It logs neither tokens nor handles, and uses IP
  addresses only in memory, to limit how often each can call it. Cloudflare carries its traffic under
  its own privacy policy. Turning notifications off in the app removes the device.

## Children

Fusebox is a tool for developers and isn't directed at children.

## Changes and contact

Changes to this page are made in this repository, so its history shows every change. Questions
about privacy: open an issue at
[github.com/DigitalPals/Fusebox/issues](https://github.com/DigitalPals/Fusebox/issues).
