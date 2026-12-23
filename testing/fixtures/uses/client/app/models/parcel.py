from odoo import api, fields, models


class Parcel(models.Model):
    _inherit = "x.parcel"

    gross_kg = fields.Float()  # definition
    net_kg = fields.Float(compute="_compute_net_kg")

    @api.depends("gross_kg")  # use
    def _compute_net_kg(self):
        """What is left of gross_kg."""
        for parcel in self:
            # gross_kg includes the pallet
            gross_kg = parcel.gross_kg  # use
            parcel.net_kg = gross_kg - 1

    def write(self, vals):
        return super().write(vals)

    def _values(self, vals):
        vals["gross_kg"] = 2  # possible
        self.env.cr.execute("SELECT gross_kg FROM x_parcel")  # possible
        pallet = self.env["x.pallet"].search([("gross_kg", ">", 1)])  # elsewhere
        pallet.write({"gross_kg": 1})  # elsewhere
        return dict(gross_kg=pallet.gross_kg)  # possible elsewhere


class Line(models.Model):
    _inherit = "x.parcel.line"

    gross_kg = fields.Float(related="parcel_id.gross_kg")  # elsewhere use
