# Sprint 2.1 — Errata: CLI Diagnostic Tools

**Tipo**: Corrección de accesibilidad, no funcionalidad nueva.  
**Fecha**: 8/Feb/2026  
**Riesgo**: Cero — solo expone código library existente vía CLI.

---

## Problema

`fsck`, `checkpoint list` y `checkpoint rollback` existen como funciones
en la library (`fsck::fsck()`, `checkpoint_list()`, `checkpoint_rollback()`),
pero no tienen entrada por terminal. Si Sprint 3 (Object Map) introduce
una regresión on-disk, no hay forma de diagnosticar sin escribir código ad-hoc.

## Solución

Agregar tres subcomandos a `engram-fs`:

```
engram-fs fsck             <image>            Verificación offline completa
engram-fs checkpoint list  <image>            Listar checkpoints válidos en el ring
engram-fs checkpoint rollback <image> <seq>   Restaurar estado a un checkpoint previo
```

## Alcance

- Solo `main.rs` modificado (~60 líneas).
- Cero cambios en módulos core.
- Cero cambios de formato on-disk.
- No requiere reformat de imagen.
