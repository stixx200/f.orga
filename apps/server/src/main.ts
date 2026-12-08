import { Logger } from '@nestjs/common';
import { NestFactory } from '@nestjs/core';
import { MikroORM } from '@mikro-orm/core';
import { assertStage } from '@forga/core-api';
import { AppModule } from './app/app.module';
import { configureHttp } from './app/http';

async function bootstrap() {
  assertStage();
  const app = await NestFactory.create(AppModule.register());
  configureHttp(app);
  app.enableShutdownHooks();

  // Apply pending migrations of core and modules before serving the first request.
  const executed = await app.get(MikroORM).migrator.up();
  if (executed.length) Logger.log(`${executed.length} migration(s) executed`);
  // Only the schema: another backend (the Rust server) serves from here on and does not migrate itself.
  if (process.env.FORGA_MIGRATE_ONLY === '1') {
    Logger.log('Migrations done (FORGA_MIGRATE_ONLY), exiting');
    await app.close();
    process.exit(0);
  }

  const port = process.env.PORT || 3000;
  // Without FORGA_HOST the server listens on all interfaces (0.0.0.0 and ::).
  const host = process.env.FORGA_HOST || undefined;
  if (host) await app.listen(port, host);
  else await app.listen(port);
  // Set when Nx waits for this server to be ready
  if (process.env.NX_READY_SIGNAL_SOCKET) {
    try {
      // Function keeps TypeScript and bundlers from rewriting or bundling the import
      const load = new Function('s', 'return import(s)') as (
        s: string,
      ) => Promise<{ emitReadySignal(server: unknown): boolean }>;
      (await load('@nx/js/ready-signal')).emitReadySignal(app.getHttpServer());
    } catch {
      // @nx/js isn't installed
    }
  }
  Logger.log(`f.orga is running at http://${host ?? 'localhost'}:${port}/api`);
}

bootstrap();
