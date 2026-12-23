from odoo import fields, models


class Truck(models.Model):
    _name = "far.truck"

    gross_kg = fields.Float()

    def empty(self):
        return not self.gross_kg
