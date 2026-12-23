from odoo import fields, models


class Parcel(models.Model):
    _name = "x.parcel"

    name = fields.Char()
    carrier = fields.Char()
    line_ids = fields.One2many("x.parcel.line", "parcel_id")

    def write(self, vals):
        return super().write(vals)

    def close(self):
        self.write({"name": "closed"})


class ParcelLine(models.Model):
    _name = "x.parcel.line"

    parcel_id = fields.Many2one("x.parcel")
    carrier = fields.Char()

    def cancel(self):
        return True


class Pallet(models.Model):
    _name = "x.pallet"

    gross_kg = fields.Float()

    def stack(self):
        self.write({"gross_kg": 1})
        return self.gross_kg
