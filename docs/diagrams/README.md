# Architecture diagrams

`architecture-dark.svg` and `architecture-light.svg` are generated from [vaportown/vapor-diagrams](https://github.com/vaportown/vapor-diagrams) using the shared Vapor design system (`OpenMono Nerd` font stack and vector icons for GitHub CSP compatibility).

## Regenerate

```sh
node ../vapor-diagrams/src/cli.ts render vapor --out docs/diagrams --name architecture --icon-mode vector
```
