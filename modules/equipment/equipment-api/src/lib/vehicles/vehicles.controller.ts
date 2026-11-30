import { Controller, ForbiddenException, Get, HttpCode, Inject, NotFoundException, Param, Post } from '@nestjs/common';
import { EntityManager } from '@mikro-orm/core';
import { type AuthenticatedUser, CurrentUser, RequirePermissions } from '@forga/core-api';
import type { Item } from '@forga/equipment-contracts';
import { ORGANIZATION, type Organization } from '@forga/masterdata-contracts';
import { EquipmentItemEntity } from '../equipment.entities.js';
import { ItemsService, READ, WRITE } from '../items/items.service.js';
import { type MirrorResult, VehicleMirror } from './vehicle-mirror.service.js';

const SETTINGS = 'equipment.settings.manage';

/** Equipment items of the vehicles of the master data (inspections, defects and documents of a vehicle). */
@Controller('equipment/vehicles')
export class VehiclesController {
  constructor(
    private readonly em: EntityManager,
    private readonly items: ItemsService,
    private readonly mirror: VehicleMirror,
    @Inject(ORGANIZATION) private readonly organization: Organization,
  ) {}

  /**
   * Reconciles all vehicles with their items (idempotent): creates missing items, updates name, department, station and
   * type, retires the items of retired vehicles, reactivates them with the vehicle and removes empty items of deleted
   * vehicles. Adds the category and types of the vehicles if they are missing. The master data events do the same per
   * vehicle; this is the repair for a missed event and for installations with vehicles from before the mirror.
   */
  @Post('sync')
  @HttpCode(200)
  @RequirePermissions(SETTINGS)
  sync(): Promise<MirrorResult> {
    return this.mirror.reconcile();
  }

  /** The item of a vehicle (`forVehicleId`); 404 while it has none. */
  @Get(':vehicleId/item')
  @RequirePermissions(READ)
  async item(@Param('vehicleId') vehicleId: string, @CurrentUser() user: AuthenticatedUser): Promise<Item> {
    return this.itemOf(vehicleId, user);
  }

  /** Creates the item of a vehicle that has none (idempotent) and returns it; `equipment.write` in the department of the vehicle. */
  @Post(':vehicleId/item')
  @HttpCode(200)
  async ensure(@Param('vehicleId') vehicleId: string, @CurrentUser() user: AuthenticatedUser): Promise<Item> {
    const vehicle = (await this.organization.vehicles({ includeRetired: true })).find((v) => v.id === vehicleId);
    if (!vehicle) throw new NotFoundException();
    if (!user.can(WRITE, vehicle.departmentId)) throw new ForbiddenException({ code: 'auth.forbidden', permissions: [WRITE] });
    await this.mirror.reconcile(vehicleId);
    return this.itemOf(vehicleId, user);
  }

  private async itemOf(vehicleId: string, user: AuthenticatedUser): Promise<Item> {
    const item = await this.em.fork().findOne(EquipmentItemEntity, { forVehicleId: vehicleId });
    if (!item || !user.can(READ, item.departmentId)) throw new NotFoundException();
    return (await this.items.toDtos([item]))[0];
  }
}
